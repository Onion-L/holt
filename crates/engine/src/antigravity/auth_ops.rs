//! Auth operations behind `StartAntigravityOperation` (task 22):
//! `authenticate`, `sign-out`, `remove-runtime`, plus the pasted
//! callback submission for a waiting browser login.
//!
//! The Antigravity operation is the UI-facing long-running unit; the
//! AuthManager operation underneath it owns the actual login. This
//! module maps between them (the auth id rides the LiveOperation) and
//! polls the auth state into the operation view: browser-waiting shows
//! as the stage, success refreshes the model catalog best-effort, and
//! cancelling the outer operation cancels the login underneath.

use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::profile;
use crate::EngineService;
use crate::antigravity::auth::AuthState;
use crate::rpc::required_string;

async fn lease_for(
    service: &EngineService,
    instance_id: &str,
) -> Result<
    (
        crate::agents::AgentInstanceRecord,
        crate::antigravity::runtime::RuntimeLease,
    ),
    String,
> {
    let record = service
        .instance_record(instance_id)
        .ok_or_else(|| format!("unknown agent instance {instance_id}"))?;
    // Selection probes are version-only; the scrubbed profile env is
    // rebuilt by the auth manager for the login itself.
    let env = std::env::vars().collect();
    let lease = service
        .antigravity_runtime
        .select(&record, env)
        .await
        .map_err(|e| e.to_string())?;
    Ok((record, lease))
}

pub(crate) async fn run_auth_operation(
    service: &EngineService,
    kind: &str,
    instance_id: Option<String>,
    operation_id: &str,
    params: &Value,
    cancel: &CancellationToken,
) -> Result<(), String> {
    match kind {
        // Runtime removal is machine-wide, not per-instance.
        "remove-runtime" => remove_runtime(service).await,
        "authenticate" | "sign-out" => {
            let instance_id = instance_id.ok_or_else(|| format!("{kind} requires instanceId"))?;
            match kind {
                "authenticate" => {
                    authenticate(service, &instance_id, operation_id, params, cancel).await
                }
                _ => sign_out(service, &instance_id).await,
            }
        }
        other => Err(format!("unknown auth operation kind {other:?}")),
    }
}

async fn authenticate(
    service: &EngineService,
    instance_id: &str,
    operation_id: &str,
    params: &Value,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let (record, lease) = lease_for(service, instance_id).await?;
    let api_key = params
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::to_string);
    if record.auth.method == "gemini-api-key" && api_key.is_none() {
        return Err("a Gemini API key is required".into());
    }
    if record.auth.requires_project()
        && record
            .auth
            .project
            .as_deref()
            .is_none_or(|p| p.trim().is_empty())
    {
        return Err(format!(
            "auth method {} requires a GCP project",
            record.auth.method
        ));
    }

    let operation = service
        .antigravity_auth
        .start_login(&record, lease, api_key)
        .await
        .map_err(|e| e.to_string())?;
    service.update_operation(operation_id, |view| {
        view.stage = Some(match operation.state {
            AuthState::WaitingForBrowser => "waiting-for-browser".into(),
            _ => "authenticating".into(),
        });
    });
    {
        let mut ops = service
            .antigravity_operations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(live) = ops.get_mut(operation_id) {
            live.auth_operation_id = Some(operation.id.clone());
        }
    }

    // Poll to a terminal state (or outer cancellation).
    loop {
        if cancel.is_cancelled() {
            let _ = service.antigravity_auth.cancel(&operation.id);
            return Err("cancelled".into());
        }
        let Some(current) = service.antigravity_auth.operation(&operation.id) else {
            return Err("auth operation disappeared".into());
        };
        match current.state {
            AuthState::WaitingForBrowser => {
                service.update_operation(operation_id, |view| {
                    view.stage = Some("waiting-for-browser".into());
                });
            }
            AuthState::Authenticating => {
                service.update_operation(operation_id, |view| {
                    view.stage = Some("authenticating".into());
                });
            }
            AuthState::Success => {
                // Best-effort catalog refresh so the picker is populated
                // the moment login lands; a refresh failure does not
                // undo a successful sign-in.
                let _ = super::operations::refresh_models(service, instance_id).await;
                return Ok(());
            }
            AuthState::Failed => {
                return Err(current
                    .error
                    .unwrap_or_else(|| "authentication failed".into()));
            }
            AuthState::Cancelled => return Err("cancelled".into()),
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

async fn sign_out(service: &EngineService, instance_id: &str) -> Result<(), String> {
    // Live sessions for this instance stop first (REQ-12).
    service
        .antigravity_sessions
        .stop_instance(instance_id)
        .await;
    let record = service
        .instance_record(instance_id)
        .ok_or_else(|| format!("unknown agent instance {instance_id}"))?;
    match lease_for(service, instance_id).await {
        Ok((_record, lease)) => {
            service.antigravity_auth.logout(&record, &lease).await?;
        }
        Err(_) => {
            // Runtime already gone: sign-out still clears Holt's side.
            crate::agents::clear_api_key(&service.providers.credentials, instance_id)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    profile::remove_profile(&service.data_dir, instance_id).map_err(|e| e.to_string())?;
    Ok(())
}

async fn remove_runtime(service: &EngineService) -> Result<(), String> {
    let target = crate::antigravity::runtime::TargetPlatform::current()
        .ok_or_else(|| "this platform has no managed Antigravity runtime".to_string())?;
    let runtime = service.antigravity_runtime.clone();
    let removed = service
        .antigravity_releases
        .cleanup_inactive(target, |prefix| {
            runtime.outstanding_leases_for_prefix(prefix) > 0
        })
        .map_err(|e| e.to_string())?;
    // With no versions left, the pointer goes too; instance records
    // and profiles are untouched (runtime removal is its own action).
    if service
        .antigravity_releases
        .list_versions(target)
        .is_empty()
    {
        let active = service
            .antigravity_releases
            .target_dir(target)
            .join("active.json");
        let _ = std::fs::remove_file(active);
    }
    let _ = removed;
    Ok(())
}

/// Delivers a pasted loopback callback URL to the login waiting behind
/// this operation (see AuthManager::submit_callback_url).
pub(crate) async fn submit_callback(service: &EngineService, params: Value) -> Result<(), String> {
    let operation_id = required_string(&params, "operationId")
        .map_err(|e| e.to_string())?
        .to_string();
    let url = required_string(&params, "url").map_err(|e| e.to_string())?;
    let auth_operation_id = {
        let ops = service
            .antigravity_operations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        ops.get(&operation_id)
            .and_then(|live| live.auth_operation_id.clone())
            .ok_or_else(|| {
                "operation is not a waiting login (no auth operation attached)".to_string()
            })?
    };
    service
        .antigravity_auth
        .submit_callback_url(&auth_operation_id, url)
        .await
        .map_err(|e| e.to_string())
}
