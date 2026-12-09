//! External Agent RPC surface (antigravity-experimental, tech-design
//! §3.12): instance listing/watching and CRUD here; models, install,
//! and auth operations land in their task slices below (`list_agent_models`,
//! `start_antigravity_operation`).
//!
//! Listing is a projection, not a probe: runtime fields come from the
//! selector's cached probes, `signed_in` stays `None` until a models
//! refresh or auth operation proves it — opening Settings must never
//! spawn sessions or touch credentials.

use holt_proto::{
    AgentInstanceView, AgentListReply, AgentModelView, AgentModelsReply, AgentRef,
    AntigravityOperationView,
};
use holt_rpc::{RpcError, RpcReply};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::required_string;
use crate::EngineService;
use crate::agents::{AgentInstanceRecord, AgentInstanceStore};
use crate::antigravity::runtime::TargetPlatform;

/// One live long-running operation (install/auth/...): its public view
/// plus the cancel token its task races.
pub(crate) struct LiveOperation {
    pub view: AntigravityOperationView,
    pub cancel: CancellationToken,
    /// The AuthManager operation behind an `authenticate` view.
    pub auth_operation_id: Option<String>,
}

impl EngineService {
    /// The current agents reply (Holt first, then instances).
    pub(crate) async fn agent_list_reply(&self) -> AgentListReply {
        let mut agents = vec![AgentInstanceView {
            id: "holt".into(),
            agent: AgentRef::Holt,
            name: "Holt Agent".into(),
            enabled: true,
            experimental: false,
            auth_method: None,
            project: None,
            location: None,
            binary_path_override: None,
            runtime_source: Some("built-in".into()),
            runtime_path: None,
            runtime_version: None,
            signed_in: None,
            model_count: 0,
            models_stale: false,
        }];
        let (experimental, records) = {
            let store = self
                .agent_instances
                .read()
                .unwrap_or_else(|e| e.into_inner());
            (
                store.experimental_enabled(),
                store
                    .list()
                    .iter()
                    .map(|r| (*r).clone())
                    .collect::<Vec<_>>(),
            )
        };
        for record in &records {
            agents.push(self.instance_view(record).await);
        }
        AgentListReply {
            experimental_enabled: experimental,
            agents,
        }
    }

    async fn instance_view(&self, record: &AgentInstanceRecord) -> AgentInstanceView {
        let (source, path, version) = self.runtime_view(record).await;
        AgentInstanceView {
            id: record.id.clone(),
            agent: AgentRef::Antigravity {
                instance_id: record.id.clone(),
            },
            name: record.name.clone(),
            enabled: record.enabled,
            experimental: true,
            auth_method: Some(record.auth.method.clone()),
            project: record.auth.project.clone(),
            location: record.auth.location.clone(),
            binary_path_override: record
                .binary_path_override
                .as_ref()
                .map(|p| p.display().to_string()),
            runtime_source: source,
            runtime_path: path,
            runtime_version: version,
            signed_in: None,
            model_count: record.model_cache.models.len(),
            models_stale: record.model_cache.stale,
        }
    }

    /// Cached-probe runtime projection: override → PATH → managed.
    async fn runtime_view(
        &self,
        record: &AgentInstanceRecord,
    ) -> (Option<String>, Option<String>, Option<String>) {
        let manager = &self.antigravity_runtime;
        if let Some(override_path) = &record.binary_path_override {
            let probe = manager.probe_path(override_path).await;
            return (
                probe.compatible.then(|| "override".to_string()),
                Some(override_path.display().to_string()),
                probe.version,
            );
        }
        if let Some(path) = manager.find_on_path() {
            let probe = manager.probe_path(&path).await;
            if probe.compatible {
                return (
                    Some("path".to_string()),
                    Some(path.display().to_string()),
                    probe.version,
                );
            }
        }
        if let Some(target) = TargetPlatform::current()
            && let Some(active) = manager.active_release(target)
        {
            let probe = manager.probe_path(&active.path).await;
            if probe.compatible {
                return (
                    Some("managed".to_string()),
                    Some(active.path.display().to_string()),
                    Some(if active.version.is_empty() {
                        probe.version.unwrap_or_default()
                    } else {
                        active.version.clone()
                    }),
                );
            }
        }
        (None, None, None)
    }

    pub(crate) async fn publish_instances(&self) {
        let reply = self.agent_list_reply().await;
        if let Ok(value) = serde_json::to_value(&reply) {
            let _ = self.agent_instances_tx.send(value);
        }
    }

    pub(super) async fn watch_agent_instances(&self) -> RpcReply {
        // Subscribe first (a send with no receivers is dropped), then
        // refresh so the first frame is the real list, not the
        // channel's placeholder initial value.
        let receiver = self.agent_instances_tx.subscribe();
        self.publish_instances().await;
        Self::watch_value(receiver)
    }

    pub(super) async fn list_agents(&self) -> Result<RpcReply, RpcError> {
        RpcReply::value(&self.agent_list_reply().await)
    }

    /// Upserts one instance record. Params `{instance}` with the full
    /// record JSON; an empty `id` mints one. Secrets never ride here —
    /// the API key enters through the authenticate operation.
    pub(super) async fn save_antigravity_instance(
        &self,
        params: Value,
    ) -> Result<RpcReply, RpcError> {
        let mut record: AgentInstanceRecord = serde_json::from_value(
            params
                .get("instance")
                .cloned()
                .ok_or_else(|| RpcError::BadParams("missing `instance`".into()))?,
        )
        .map_err(|e| RpcError::BadParams(format!("invalid instance: {e}")))?;
        if record.id.trim().is_empty() {
            record.id = uuid::Uuid::new_v4().to_string();
        }
        if record.name.trim().is_empty() {
            record.name = format!("Antigravity {}", &record.id[..8.min(record.id.len())]);
        }
        {
            let mut store = self
                .agent_instances
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let result = if store.get(&record.id).is_some() {
                let id = record.id.clone();
                store.update(&id, |existing| {
                    existing.name = record.name.clone();
                    existing.auth = record.auth.clone();
                    existing.enabled = record.enabled;
                    existing.binary_path_override = record.binary_path_override.clone();
                })
            } else {
                store.create(record.clone())
            };
            result.map_err(|e| RpcError::Failed(e.to_string()))?;
        }
        self.publish_instances().await;
        RpcReply::value(&self.agent_list_reply().await)
    }

    pub(super) async fn set_antigravity_experimental_enabled(
        &self,
        params: Value,
    ) -> Result<RpcReply, RpcError> {
        let enabled = params
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| RpcError::BadParams("missing `enabled`".into()))?;
        {
            let mut store = self
                .agent_instances
                .write()
                .unwrap_or_else(|e| e.into_inner());
            store
                .set_experimental_enabled(enabled)
                .map_err(|e| RpcError::Failed(e.to_string()))?;
        }
        if !enabled {
            // Turning the experiment off stops every live native
            // session (REQ-02: nothing external runs while disabled).
            for record in self.instance_records() {
                self.antigravity_sessions.stop_instance(&record.id).await;
            }
        }
        self.publish_instances().await;
        RpcReply::value(&self.agent_list_reply().await)
    }

    pub(super) async fn set_agent_instance_enabled(
        &self,
        params: Value,
    ) -> Result<RpcReply, RpcError> {
        let instance_id = required_string(&params, "instanceId")?.to_string();
        let enabled = params
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| RpcError::BadParams("missing `enabled`".into()))?;
        if !enabled {
            // Stopping sessions is part of disabling (REQ-12); the
            // confirmation itself is the UI's, taken before this call.
            self.antigravity_sessions.stop_instance(&instance_id).await;
        }
        {
            let mut store = self
                .agent_instances
                .write()
                .unwrap_or_else(|e| e.into_inner());
            store
                .set_enabled(&instance_id, enabled)
                .map_err(|e| RpcError::Failed(e.to_string()))?;
        }
        self.publish_instances().await;
        RpcReply::value(&self.agent_list_reply().await)
    }

    pub(super) async fn remove_antigravity_instance(
        &self,
        params: Value,
    ) -> Result<RpcReply, RpcError> {
        let instance_id = required_string(&params, "instanceId")?.to_string();
        self.antigravity_sessions.stop_instance(&instance_id).await;
        {
            let mut store = self
                .agent_instances
                .write()
                .unwrap_or_else(|e| e.into_inner());
            store
                .remove(&instance_id)
                .map_err(|e| RpcError::Failed(e.to_string()))?;
        }
        self.publish_instances().await;
        RpcReply::value(&self.agent_list_reply().await)
    }

    pub(crate) fn instance_records(&self) -> Vec<AgentInstanceRecord> {
        self.agent_instances
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .list()
            .iter()
            .map(|r| (*r).clone())
            .collect()
    }

    pub(crate) fn instance_record(&self, id: &str) -> Option<AgentInstanceRecord> {
        self.agent_instances
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub(crate) fn with_instance_store<R>(&self, f: impl FnOnce(&mut AgentInstanceStore) -> R) -> R {
        let mut store = self
            .agent_instances
            .write()
            .unwrap_or_else(|e| e.into_inner());
        f(&mut store)
    }

    // -- Operations registry (install/auth land in task 21/22) ---------

    pub(crate) fn operations_snapshot(&self) -> Vec<AntigravityOperationView> {
        let ops = self
            .antigravity_operations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut views: Vec<AntigravityOperationView> =
            ops.values().map(|live| live.view.clone()).collect();
        views.sort_by(|a, b| a.id.cmp(&b.id));
        views
    }

    pub(crate) fn publish_operations(&self) {
        let views = self.operations_snapshot();
        if let Ok(value) = serde_json::to_value(&views) {
            let _ = self.antigravity_operations_tx.send(value);
        }
    }

    pub(crate) fn upsert_operation(&self, view: AntigravityOperationView) {
        let mut ops = self
            .antigravity_operations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match ops.get_mut(&view.id) {
            Some(live) => live.view = view,
            None => {
                ops.insert(
                    view.id.clone(),
                    LiveOperation {
                        view,
                        cancel: CancellationToken::new(),
                        auth_operation_id: None,
                    },
                );
            }
        }
        drop(ops);
        self.publish_operations();
    }

    pub(crate) fn update_operation(&self, id: &str, f: impl FnOnce(&mut AntigravityOperationView)) {
        {
            let mut ops = self
                .antigravity_operations
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(live) = ops.get_mut(id) {
                f(&mut live.view);
            }
        }
        self.publish_operations();
    }

    pub(crate) fn operation_cancel(&self, id: &str) -> Option<CancellationToken> {
        self.antigravity_operations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .map(|live| live.cancel.clone())
    }

    pub(super) fn watch_antigravity_operations(&self) -> RpcReply {
        Self::watch_value(self.antigravity_operations_tx.subscribe())
    }

    pub(super) async fn start_antigravity_operation(
        &self,
        params: Value,
    ) -> Result<RpcReply, RpcError> {
        crate::antigravity::operations::start(self, params).await
    }

    pub(super) fn cancel_antigravity_operation(&self, params: Value) -> Result<RpcReply, RpcError> {
        let operation_id = required_string(&params, "operationId")?.to_string();
        let running = self
            .antigravity_operations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&operation_id)
            .is_some_and(|live| live.view.state == "running");
        match self.operation_cancel(&operation_id) {
            Some(cancel) if running => {
                cancel.cancel();
                self.update_operation(&operation_id, |view| {
                    view.state = "cancelled".into();
                });
                RpcReply::value(&json!({}))
            }
            Some(_) => Err(RpcError::BadParams(format!(
                "operation {operation_id} already finished"
            ))),
            None => Err(RpcError::BadParams(format!(
                "unknown operation {operation_id}"
            ))),
        }
    }

    pub(super) async fn submit_antigravity_callback(
        &self,
        params: Value,
    ) -> Result<RpcReply, RpcError> {
        crate::antigravity::operations::submit_callback(self, params).await
    }

    pub(super) async fn list_agent_models(&self, params: Value) -> Result<RpcReply, RpcError> {
        crate::antigravity::operations::list_models(self, params).await
    }
}

pub(crate) fn models_reply(record: &AgentInstanceRecord) -> AgentModelsReply {
    AgentModelsReply {
        instance_id: record.id.clone(),
        models: record
            .model_cache
            .models
            .iter()
            .map(|m| AgentModelView {
                id: m.id.clone(),
                name: m.name.clone(),
                thinking_levels: m.thinking_levels.clone(),
                supports_images: m.supports_images,
                context_window: m.context_window,
            })
            .collect(),
        stale: record.model_cache.stale,
        fetched_at: record.model_cache.fetched_at,
    }
}
