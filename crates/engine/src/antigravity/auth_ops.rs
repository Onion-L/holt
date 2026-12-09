//! Auth operations behind `StartAntigravityOperation` (task 22):
//! authenticate / sign-out / remove-runtime. Filled in by the auth
//! operation slice; the dispatcher in `operations.rs` already routes
//! here so operation kinds stay stable across commits.

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::EngineService;

pub(crate) async fn run_auth_operation(
    _service: &EngineService,
    kind: &str,
    _instance_id: Option<String>,
    _operation_id: &str,
    _cancel: &CancellationToken,
) -> Result<(), String> {
    Err(format!("{kind} operations are not wired yet"))
}

pub(crate) async fn submit_callback(
    _service: &EngineService,
    _params: Value,
) -> Result<(), String> {
    Err("no auth operation is waiting for a callback".into())
}
