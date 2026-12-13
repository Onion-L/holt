use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use futures::future::join_all;
use holt_rpc::mcp::{PresetError, PresetStatus};
use rmcp::model::Tool;
use uuid::Uuid;

use super::{
    AgentTool, LiveServer, McpPool, McpServer, PoolState, config, connect_fresh,
    preset_auth::Version, preset_connect::Purpose, tool_name_is_legal, wrap_server_tool,
};

#[derive(Clone)]
enum Source {
    Manual(McpServer),
    Preset {
        installation_id: Uuid,
        disabled: Vec<String>,
    },
}

#[derive(Clone, Default)]
pub(crate) struct Selection(BTreeMap<String, Source>);

impl Selection {
    pub(crate) fn names(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
}

#[derive(Default)]
pub(crate) struct MountedTools {
    pub(crate) tools: Vec<AgentTool>,
    pub(crate) installations: HashMap<String, Uuid>,
    pub(crate) revoked_grants: Vec<Uuid>,
}

/// A slot belongs to one manual definition or one preset credential version.
/// Removing the slot detaches both its cached service and its in-flight opener.
pub(super) struct Slot {
    pub(super) version: Option<Version>,
    pub(super) live: tokio::sync::Mutex<Option<Arc<LiveServer>>>,
}

impl PoolState {
    fn slot(&mut self, name: &str, version: Option<Version>) -> Arc<Slot> {
        if self
            .connections
            .get(name)
            .is_some_and(|slot| slot.version != version)
        {
            self.connections.remove(name);
        }
        self.connections
            .entry(name.to_owned())
            .or_insert_with(|| {
                Arc::new(Slot {
                    version,
                    live: Default::default(),
                })
            })
            .clone()
    }

    pub(super) fn preset_slot(
        &mut self,
        id: &str,
        version: Version,
    ) -> Result<Arc<Slot>, PresetError> {
        self.validate_version(id, version)?;
        if self.definitions().contains_key(id)
            || !self
                .presets
                .installation(id, version.installation_id)?
                .enabled
        {
            return Err(PresetError::StaleInstallation);
        }
        Ok(self.slot(id, Some(version)))
    }

    pub(super) fn current(&self, name: &str, slot: &Arc<Slot>) -> bool {
        self.connections
            .get(name)
            .is_some_and(|current| Arc::ptr_eq(current, slot))
    }
}

impl McpPool {
    /// Select without opening a transport. The preview retains this selection
    /// between its loading frame and the full assembly.
    pub(crate) fn selection(&self) -> Selection {
        let settings = self.settings();
        if let Some(error) = settings.validation_error {
            tracing::warn!(target: "holt::mcp", %error, "keeping the last good MCP definitions");
        }
        let mut selected = BTreeMap::new();
        for row in settings.catalog.presets {
            if row.status == PresetStatus::Installed
                && let Some(record) = row.installation
                && record.enabled
            {
                selected.insert(
                    row.id,
                    Source::Preset {
                        installation_id: record.installation_id,
                        disabled: record.disabled_tools,
                    },
                );
            }
        }
        for (name, server) in settings.servers {
            if server.enabled {
                selected.insert(name, Source::Manual(server));
            }
        }
        Selection(selected)
    }

    pub(crate) async fn agent_tools(self: &Arc<Self>, selection: Selection) -> MountedTools {
        self.mount_tools(selection, true).await
    }

    pub(crate) async fn preview_agent_tools(
        self: &Arc<Self>,
        selection: Selection,
    ) -> MountedTools {
        self.mount_tools(selection, false).await
    }

    async fn mount_tools(
        self: &Arc<Self>,
        selection: Selection,
        consume_revocations: bool,
    ) -> MountedTools {
        let groups = join_all(
            selection
                .0
                .into_iter()
                .map(|(name, source)| self.agent_tools_for(name, source)),
        )
        .await;
        let mut mounted = MountedTools::default();
        let mut seen = HashSet::new();
        let mut ambiguous = HashSet::new();
        for (id, tools) in groups.into_iter().flatten() {
            for tool in tools {
                if !seen.insert(tool.name.clone()) {
                    ambiguous.insert(tool.name);
                    continue;
                }
                if let Some(id) = id {
                    mounted.installations.insert(tool.name.clone(), id);
                }
                mounted.tools.push(tool);
            }
        }
        mounted.tools.retain(|tool| !ambiguous.contains(&tool.name));
        mounted
            .installations
            .retain(|name, _| !ambiguous.contains(name));
        if consume_revocations {
            mounted.revoked_grants = self.state().revoked_grants.drain().collect();
        }
        mounted
    }

    async fn agent_tools_for(
        self: &Arc<Self>,
        name: String,
        source: Source,
    ) -> Option<(Option<Uuid>, Vec<AgentTool>)> {
        let (connection, list, installation_id) = match &source {
            Source::Manual(server) => {
                let (live, list) = self.manual_tools(&name, server).await?;
                (live, list, None)
            }
            Source::Preset {
                installation_id, ..
            } => {
                match self
                    .open_installed(&name, *installation_id, Purpose::Runtime, None)
                    .await
                {
                    Ok((version, live, list)) => (live, list, Some(version.installation_id)),
                    Err(code) => {
                        tracing::warn!(target: "holt::mcp", server = %name, ?code, "skipping MCP preset for this turn");
                        return None;
                    }
                }
            }
        };
        let tools = list
            .into_iter()
            .filter(|tool| match &source {
                Source::Manual(server) => server.allows_tool(&tool.name),
                Source::Preset { disabled, .. } => config::allows_tool(&[], disabled, &tool.name),
            })
            .map(|tool| wrap_server_tool(&name, tool, &connection))
            .collect();
        Some((installation_id, tools))
    }

    async fn manual_tools(
        &self,
        name: &str,
        server: &McpServer,
    ) -> Option<(Arc<LiveServer>, Vec<Tool>)> {
        let slot = {
            let mut state = self.state();
            if state.definitions().get(name) != Some(server) {
                return None;
            }
            state.slot(name, None)
        };
        let mut live = slot.live.lock().await;
        if !self.state().current(name, &slot) {
            return None;
        }
        if let Some(cached) = live.as_ref() {
            let timeout = Duration::from_millis(server.startup_timeout_ms);
            if let Ok(Ok(list)) = tokio::time::timeout(timeout, cached.list_tools()).await
                && list.iter().all(|tool| tool_name_is_legal(&tool.name))
            {
                return self
                    .state()
                    .current(name, &slot)
                    .then(|| (cached.clone(), list));
            }
            *live = None;
        }
        let (connection, tools) = connect_fresh(name, server).await?;
        let mut state = self.state();
        let _ = state.refresh();
        if !state.current(name, &slot) {
            return None;
        }
        *live = Some(connection.clone());
        Some((connection, tools))
    }
}

#[cfg(test)]
mod tests;
