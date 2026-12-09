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

pub(crate) async fn start(_service: &EngineService, params: Value) -> Result<RpcReply, RpcError> {
    let kind = params
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    Err(RpcError::BadParams(format!(
        "unknown antigravity operation kind {kind:?}"
    )))
}

pub(crate) async fn submit_callback(
    _service: &EngineService,
    _params: Value,
) -> Result<RpcReply, RpcError> {
    Err(RpcError::BadParams(
        "no auth operation is waiting for a callback".into(),
    ))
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
