//! Long-running Antigravity operations behind
//! `StartAntigravityOperation`: install/update (release downloads with
//! progress), authenticate/sign-out (task 22), and model refresh.
//! Each start mints an operation id, records its view for
//! `WatchAntigravityOperations`, and spawns the work on a cancel token;
//! duplicate starts for the same kind+instance return the live one.

use holt_rpc::{RpcError, RpcReply};
use serde_json::Value;

use crate::EngineService;
use crate::rpc::agents::models_reply;
use crate::rpc::required_string;

pub(crate) async fn list_models(
    service: &EngineService,
    params: Value,
) -> Result<RpcReply, RpcError> {
    let instance_id = required_string(&params, "instanceId")?.to_string();
    let record = service
        .instance_record(&instance_id)
        .ok_or_else(|| RpcError::BadParams(format!("unknown agent instance {instance_id}")))?;
    RpcReply::value(&models_reply(&record))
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
