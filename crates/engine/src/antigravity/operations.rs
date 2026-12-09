//! Long-running Antigravity operations behind
//! `StartAntigravityOperation`: install/update (release downloads with
//! progress), authenticate/sign-out (task 22), and model refresh.
//! Each start mints an operation id, records its view for
//! `WatchAntigravityOperations`, and spawns the work on a cancel token;
//! duplicate starts for the same kind+instance return the live one.

use holt_proto::{AgentModelsReply, AntigravityOperationView};
use holt_rpc::{RpcError, RpcReply};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::EngineService;
use crate::antigravity::catalog;
use crate::antigravity::profile;
use crate::rpc::agents::models_reply;
use crate::rpc::required_string;

/// One discovery round against the instance's runtime, folded into its
/// cached catalog. On failure the last good list survives, marked
/// stale (REQ-21); with no cache at all the error surfaces.
pub(crate) async fn refresh_models(
    service: &EngineService,
    instance_id: &str,
) -> Result<AgentModelsReply, String> {
    let record = service
        .instance_record(instance_id)
        .ok_or_else(|| format!("unknown agent instance {instance_id}"))?;
    let stored_key =
        crate::agents::reveal_api_key(&service.providers.credentials, instance_id).await;
    let env = profile::child_env(
        &service.data_dir,
        &record,
        stored_key.as_deref(),
        &std::env::vars().collect(),
    );
    // Selection failures take the same stale-serving path as discovery
    // failures: the last good catalog stays available, marked stale.
    let discover_result = async {
        let lease = service
            .antigravity_runtime
            .select(&record, env.clone())
            .await
            .map_err(|e| e.to_string())?;
        let profile_dir = crate::agents::profile_dir(&service.data_dir, instance_id);
        crate::agents::ensure_profile_dir(&service.data_dir, instance_id)
            .map_err(|e| e.to_string())?;
        catalog::discover(&lease, &env, &profile_dir).await
    }
    .await;
    match discover_result {
        Ok(discovered) => {
            let models = discovered.models.clone();
            service.with_instance_store(|store| {
                let _ = store.refresh_model_cache(instance_id, models);
            });
            let record = service
                .instance_record(instance_id)
                .ok_or_else(|| format!("unknown agent instance {instance_id}"))?;
            Ok(models_reply(&record))
        }
        Err(reason) => {
            if record.model_cache.models.is_empty() {
                Err(reason)
            } else {
                service.with_instance_store(|store| {
                    let _ = store.mark_model_cache_stale(instance_id);
                });
                let record = service
                    .instance_record(instance_id)
                    .ok_or_else(|| format!("unknown agent instance {instance_id}"))?;
                Ok(models_reply(&record))
            }
        }
    }
}

pub(crate) async fn list_models(
    service: &EngineService,
    params: Value,
) -> Result<RpcReply, RpcError> {
    let instance_id = required_string(&params, "instanceId")?.to_string();
    let refresh = params
        .get("refresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let record = service
        .instance_record(&instance_id)
        .ok_or_else(|| RpcError::BadParams(format!("unknown agent instance {instance_id}")))?;
    if !refresh && !record.model_cache.models.is_empty() {
        return RpcReply::value(&models_reply(&record));
    }
    match refresh_models(service, &instance_id).await {
        Ok(reply) => RpcReply::value(&reply),
        Err(reason) => Err(RpcError::Failed(reason)),
    }
}

pub(crate) async fn start(service: &EngineService, params: Value) -> Result<RpcReply, RpcError> {
    let kind = params
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let instance_id = params
        .get("instanceId")
        .and_then(Value::as_str)
        .map(str::to_string);
    match kind.as_str() {
        "install" | "update" | "refresh-models" | "authenticate" | "sign-out"
        | "remove-runtime" => {}
        other => {
            return Err(RpcError::BadParams(format!(
                "unknown antigravity operation kind {other:?}"
            )));
        }
    }

    // Idempotent starts: a live operation of the same kind+instance is
    // returned instead of racing a second download/login (REQ-10/16).
    if let Some(existing) = service
        .antigravity_operations
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .find(|live| {
            live.view.state == "running"
                && live.view.kind == kind
                && live.view.instance_id == instance_id
        })
        .map(|live| live.view.id.clone())
    {
        return RpcReply::value(&serde_json::json!({ "operationId": existing }));
    }

    let (mut view, cancel) = new_operation_view(&kind, instance_id.clone());
    let operation_id = view.id.clone();
    view.stage = Some("starting".into());
    service
        .antigravity_operations
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            operation_id.clone(),
            crate::rpc::agents::LiveOperation {
                view,
                cancel: cancel.clone(),
                auth_operation_id: None,
            },
        );
    service.publish_operations();

    let service = service.clone();
    let task_operation_id = operation_id.clone();
    let task_params = params.clone();
    tokio::spawn(async move {
        let operation_id = &task_operation_id;
        let result = run_operation(
            &service,
            &kind,
            instance_id,
            operation_id,
            &task_params,
            &cancel,
        )
        .await;
        match result {
            Ok(()) => {
                service.update_operation(&operation_id, |view| {
                    view.state = "succeeded".into();
                    view.stage = Some("done".into());
                });
            }
            Err(reason) => {
                if cancel.is_cancelled() {
                    service.update_operation(&operation_id, |view| {
                        view.state = "cancelled".into();
                    });
                } else {
                    service.update_operation(&operation_id, |view| {
                        view.state = "failed".into();
                        view.error = Some(reason);
                    });
                }
            }
        }
        service.publish_instances().await;
    });

    RpcReply::value(&serde_json::json!({ "operationId": operation_id }))
}

async fn run_operation(
    service: &EngineService,
    kind: &str,
    instance_id: Option<String>,
    operation_id: &str,
    params: &Value,
    cancel: &CancellationToken,
) -> Result<(), String> {
    match kind {
        "install" | "update" => install_runtime(service, operation_id, cancel).await,
        "refresh-models" => {
            let instance_id =
                instance_id.ok_or_else(|| "refresh-models requires instanceId".to_string())?;
            refresh_models(service, &instance_id).await?;
            Ok(())
        }
        "authenticate" | "sign-out" | "remove-runtime" => {
            crate::antigravity::auth_ops::run_auth_operation(
                service,
                kind,
                instance_id,
                operation_id,
                params,
                cancel,
            )
            .await
        }
        other => Err(format!("unknown antigravity operation kind {other:?}")),
    }
}

/// Installs (or updates to) the managed runtime for this platform,
/// streaming real progress into the operation view. On success the
/// previous version's directory is reclaimed once no lease pins it.
async fn install_runtime(
    service: &EngineService,
    operation_id: &str,
    cancel: &CancellationToken,
) -> Result<(), String> {
    use crate::antigravity::release::InstallProgress;
    let target = crate::antigravity::runtime::TargetPlatform::current()
        .ok_or_else(|| "this platform has no managed Antigravity runtime".to_string())?;
    let releases = service.antigravity_releases.clone();
    let service_for_progress = service.clone();
    let operation_id_owned = operation_id.to_string();
    let mut last_published = 0u64;
    let result = releases
        .install(target, cancel, |progress| {
            let (stage, downloaded, total) = match &progress {
                InstallProgress::Downloading { received, total } => {
                    ("downloading".to_string(), Some(*received), *total)
                }
                InstallProgress::Verifying => ("verifying".into(), None, None),
                InstallProgress::Extracting => ("extracting".into(), None, None),
                InstallProgress::Probing => ("probing".into(), None, None),
                InstallProgress::Activating => ("activating".into(), None, None),
                InstallProgress::Done => ("done".into(), None, None),
            };
            // Throttle download heartbeats to ~1MiB steps; stage
            // changes always publish.
            let due = downloaded
                .map(|n| n.saturating_sub(last_published) >= 1024 * 1024)
                .unwrap_or(true);
            if !due {
                return;
            }
            if let Some(n) = downloaded {
                last_published = n;
            }
            service_for_progress.update_operation(&operation_id_owned, |view| {
                view.stage = Some(stage);
                if downloaded.is_some() {
                    view.downloaded_bytes = downloaded;
                }
                if total.is_some() {
                    view.total_bytes = total;
                }
            });
        })
        .await;
    match result {
        Ok(_release) => {
            let runtime = service.antigravity_runtime.clone();
            let _ = releases.cleanup_inactive(target, |prefix| {
                runtime.outstanding_leases_for_prefix(prefix) > 0
            });
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) async fn submit_callback(
    service: &EngineService,
    params: Value,
) -> Result<RpcReply, RpcError> {
    crate::antigravity::auth_ops::submit_callback(service, params)
        .await
        .map_err(RpcError::BadParams)?;
    RpcReply::value(&serde_json::json!({}))
}

pub(crate) fn new_operation_view(
    kind: &str,
    instance_id: Option<String>,
) -> (AntigravityOperationView, CancellationToken) {
    (
        AntigravityOperationView {
            id: uuid::Uuid::new_v4().to_string(),
            kind: kind.to_string(),
            instance_id,
            state: "running".into(),
            downloaded_bytes: None,
            total_bytes: None,
            stage: None,
            error: None,
        },
        CancellationToken::new(),
    )
}
