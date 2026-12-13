use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use holt_rpc::{
    RpcError, RpcErrorCode,
    mcp::{PresetError, PresetRepairHint, PresetSettings, PresetStatus, UpdateMcpPreset},
};
use uuid::Uuid;

use super::{
    EngineError, McpPool, McpServer, McpStore,
    preset_auth::{AuthState, Version},
    preset_connect::Purpose,
    preset_store::PresetStore,
    presets::{self, Candidate},
    runtime::Slot,
    tool_name_is_legal,
};

pub(super) struct PoolState {
    pub(super) servers: McpStore,
    pub(super) presets: PresetStore,
    pub(super) auth: HashMap<Uuid, AuthState>,
    tool_counts: HashMap<Uuid, usize>,
    pub(super) connections: HashMap<String, Arc<Slot>>,
    pub(super) revoked_grants: HashSet<Uuid>,
}

pub(crate) struct Settings {
    pub servers: BTreeMap<String, McpServer>,
    pub validation_error: Option<String>,
    pub catalog: PresetSettings,
}

impl PoolState {
    pub(super) fn load(data_dir: &Path) -> Result<Self, EngineError> {
        Ok(Self {
            servers: McpStore::load(data_dir)?,
            presets: PresetStore::load(data_dir),
            auth: HashMap::new(),
            tool_counts: HashMap::new(),
            connections: HashMap::new(),
            revoked_grants: HashSet::new(),
        })
    }

    pub(super) fn refresh(&mut self) -> Result<(), String> {
        let previous = self.servers.refresh()?;
        let current = self.servers.get();
        self.connections.retain(|name, slot| match slot.version {
            Some(_) => !current.contains_key(name),
            None => current
                .get(name)
                .is_some_and(|server| server.enabled && previous.get(name) == Some(server)),
        });
        Ok(())
    }

    pub(super) fn definitions(&self) -> &BTreeMap<String, McpServer> {
        self.servers.get()
    }

    pub(super) fn check_install(
        &mut self,
        id: &str,
        expected: Option<Uuid>,
    ) -> Result<(), PresetError> {
        presets::find(id).ok_or(PresetError::InvalidParams)?;
        self.refresh()
            .map_err(|_| PresetError::ManualConfigInvalid)?;
        self.check_identity(id, expected)
    }

    pub(super) fn check_identity(
        &self,
        id: &str,
        expected: Option<Uuid>,
    ) -> Result<(), PresetError> {
        if self.servers.get().contains_key(id) {
            return Err(PresetError::NameConflict);
        }
        if self.presets.identity(id)? != expected {
            return Err(PresetError::StaleInstallation);
        }
        Ok(())
    }
}

impl McpPool {
    pub(crate) fn settings(&self) -> Settings {
        let mut state = self.state();
        let validation_error = state.refresh().err();
        let servers = state.definitions().clone();
        let mut catalog = state.presets.settings_at(self.now());
        for preset in &mut catalog.presets {
            if let Some(record) = &mut preset.installation {
                record.tool_count = state.tool_counts.get(&record.installation_id).copied();
                if let Some(error) = state
                    .auth
                    .get(&record.installation_id)
                    .and_then(|auth| auth.error)
                {
                    preset.status = PresetStatus::NeedsAuth;
                    preset.auth_error = Some(error);
                    if error == PresetError::RefreshSaveFailed {
                        record.repair_hint = Some(PresetRepairHint::CheckStorageAndReconnect);
                    }
                }
            }
            if servers.contains_key(&preset.id) {
                preset.status = PresetStatus::NameConflict;
            }
        }
        Settings {
            servers,
            validation_error,
            catalog,
        }
    }

    pub(crate) fn edit_manual(
        &self,
        name: &str,
        server: Option<McpServer>,
    ) -> Result<(), RpcError> {
        let mut state = self.state();
        state.refresh().map_err(RpcError::Failed)?;
        let mut servers = state.definitions().clone();
        if let Some(server) = server {
            if state
                .presets
                .identity(name)
                .is_ok_and(|identity| identity.is_some())
            {
                return Err(RpcError::Coded {
                    code: RpcErrorCode::McpNameConflict,
                    message: format!("MCP name {name:?} is reserved by an installed preset"),
                });
            }
            servers.insert(name.into(), server);
        } else if servers.remove(name).is_none() {
            return Err(RpcError::BadParams(format!("unknown mcp server {name:?}")));
        }
        state
            .servers
            .save(servers)
            .map_err(|error| RpcError::Failed(error.to_string()))?;
        state.connections.remove(name);
        Ok(())
    }

    pub(crate) fn update_preset(&self, request: UpdateMcpPreset) -> Result<(), PresetError> {
        if request.read_only.is_some() {
            return Err(PresetError::InvalidParams);
        }
        let mut state = self.state();
        state.presets.update(
            &request.preset_id,
            request.expected_installation_id,
            request.enabled,
            request.disabled_tools,
            None,
        )?;
        if request.enabled == Some(false) && !state.servers.get().contains_key(&request.preset_id) {
            state.connections.remove(&request.preset_id);
        }
        Ok(())
    }

    pub(crate) async fn set_read_only(
        self: &Arc<Self>,
        request: UpdateMcpPreset,
    ) -> Result<PresetSettings, PresetError> {
        let Some(read_only) = request.read_only else {
            return Err(PresetError::InvalidParams);
        };
        let preset = presets::find(&request.preset_id).ok_or(PresetError::InvalidParams)?;
        if preset.read_only.is_none()
            || request
                .disabled_tools
                .as_ref()
                .is_some_and(|names| names.iter().any(|name| !tool_name_is_legal(name)))
        {
            return Err(PresetError::InvalidParams);
        }
        let _attempt = self.attempts[preset.id]
            .clone()
            .try_lock_owned()
            .map_err(|_| PresetError::Busy)?;
        self.state()
            .check_identity(preset.id, Some(request.expected_installation_id))?;
        let (version, live, tools) = self
            .open_installed(
                preset.id,
                request.expected_installation_id,
                Purpose::Probe,
                Some(read_only),
            )
            .await?;
        Arc::into_inner(live)
            .expect("probe owns its connection")
            .shutdown()
            .await;
        let mut state = self.state();
        state.check_identity(preset.id, Some(request.expected_installation_id))?;
        state.validate_version(preset.id, version)?;
        state.presets.update(
            preset.id,
            request.expected_installation_id,
            request.enabled,
            request.disabled_tools,
            Some(read_only),
        )?;
        state.bump(preset.id, version);
        state
            .revoked_grants
            .insert(request.expected_installation_id);
        state
            .tool_counts
            .insert(request.expected_installation_id, tools.len());
        if request.enabled == Some(false) && !state.servers.get().contains_key(preset.id) {
            state.connections.remove(preset.id);
        }
        let mut catalog = state.presets.settings_at(self.now());
        if let Some(view) = catalog.presets.iter_mut().find(|row| row.id == preset.id)
            && let Some(record) = &mut view.installation
        {
            record.tool_count = Some(tools.len());
        }
        Ok(catalog)
    }

    pub(crate) fn remove_preset(&self, id: &str, expected: Uuid) -> Result<(), PresetError> {
        let mut state = self.state();
        state.presets.remove(id, expected)?;
        state.auth.remove(&expected);
        state.tool_counts.remove(&expected);
        state.revoked_grants.remove(&expected);
        if !state.servers.get().contains_key(id) {
            state.connections.remove(id);
        }
        Ok(())
    }

    pub(super) fn check_install(
        &self,
        id: &str,
        expected: Option<Uuid>,
    ) -> Result<(), PresetError> {
        self.state().check_install(id, expected)
    }

    pub(super) fn install_preset(
        &self,
        id: &str,
        expected: Option<Uuid>,
        candidate: Candidate,
        tool_count: usize,
    ) -> Result<Uuid, PresetError> {
        let mut state = self.state();
        state.check_install(id, expected)?;
        if holt_rpc::request_cancelled() {
            return Err(PresetError::Cancelled);
        }
        if tool_count == 0 {
            return Err(PresetError::NoTools);
        }
        let identity = state.presets.install(id, expected, candidate)?;
        state.tool_counts.insert(identity, tool_count);
        if let Some(old) = expected {
            state.auth.remove(&old);
            state.tool_counts.remove(&old);
            state.revoked_grants.remove(&old);
        }
        state.connections.remove(id);
        Ok(identity)
    }

    pub(super) fn record_tool_count(
        &self,
        id: &str,
        version: Version,
        count: usize,
    ) -> Result<(), PresetError> {
        let mut state = self.state();
        state.validate_version(id, version)?;
        state.tool_counts.insert(version.installation_id, count);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::config;
    use holt_rpc::mcp::PresetMethod;
    use std::{fs, sync::Barrier};
    use tempfile::tempdir;

    fn direct() -> Candidate {
        Candidate {
            method: PresetMethod::Direct,
            credential: None,
            account_label: None,
        }
    }

    #[test]
    fn install_rechecks_hand_edits_and_rejects_late_probe_results() {
        let dir = tempdir().unwrap();
        let manual = dir.path().join(config::FILE_NAME);
        let pool = McpPool::load(dir.path()).unwrap();
        let id = "deepwiki";
        pool.check_install(id, None).unwrap();
        fs::write(
            &manual,
            r#"{"mcpServers":{"deepwiki":{"command":"manual"}}}"#,
        )
        .unwrap();
        assert_eq!(
            pool.install_preset(id, None, direct(), 1),
            Err(PresetError::NameConflict)
        );
        assert_eq!(pool.check_install(id, None), Err(PresetError::NameConflict));
        fs::write(&manual, "{broken").unwrap();
        assert_eq!(
            pool.check_install(id, None),
            Err(PresetError::ManualConfigInvalid)
        );
        assert_eq!(
            pool.install_preset(id, None, direct(), 1),
            Err(PresetError::ManualConfigInvalid)
        );
        assert!(pool.state().definitions().contains_key(id));
        assert!(!dir.path().join("mcp-presets.json").exists());
        fs::remove_file(manual).unwrap();
        let first = pool.install_preset(id, None, direct(), 1).unwrap();
        assert_eq!(
            pool.check_install(id, None),
            Err(PresetError::StaleInstallation)
        );
        let first_version = pool.state().version(first);
        pool.record_tool_count(id, first_version, 3).unwrap();
        let count = |pool: &McpPool| {
            pool.settings()
                .catalog
                .presets
                .into_iter()
                .find(|preset| preset.id == id)
                .unwrap()
                .installation
                .unwrap()
                .tool_count
        };
        assert_eq!(count(&pool), Some(3));
        assert_eq!(count(&McpPool::load(dir.path()).unwrap()), None);
        let second = pool.install_preset(id, Some(first), direct(), 2).unwrap();
        let second_version = pool.state().version(second);
        assert_eq!(
            pool.record_tool_count(id, first_version, 9),
            Err(PresetError::StaleInstallation)
        );
        assert_eq!(count(&pool), Some(2));
        pool.remove_preset(id, second).unwrap();
        assert_eq!(
            pool.record_tool_count(id, second_version, 2),
            Err(PresetError::StaleInstallation)
        );
    }

    #[test]
    fn racing_install_and_manual_save_have_one_owner_on_disk() {
        let dir = tempdir().unwrap();
        let pool = McpPool::load(dir.path()).unwrap();
        let id = "deepwiki";
        let manual = config::parse_server(id, &serde_json::json!({"command":"manual"})).unwrap();
        pool.check_install(id, None).unwrap();
        let barrier = Barrier::new(2);
        std::thread::scope(|scope| {
            let install = scope.spawn(|| {
                barrier.wait();
                pool.install_preset(id, None, direct(), 1)
            });
            barrier.wait();
            let save = pool.edit_manual(id, Some(manual));
            let installed = install.join().unwrap();
            let restarted = McpPool::load(dir.path()).unwrap().settings();
            assert_eq!(restarted.servers.contains_key(id), save.is_ok());
            assert_eq!(
                restarted
                    .catalog
                    .presets
                    .iter()
                    .find(|preset| preset.id == id)
                    .unwrap()
                    .installation
                    .is_some(),
                installed.is_ok()
            );
            match installed {
                Ok(_) => assert_eq!(
                    save.unwrap_err().code(),
                    Some(RpcErrorCode::McpNameConflict)
                ),
                Err(error) => {
                    assert_eq!(error, PresetError::NameConflict);
                    save.unwrap();
                }
            }
        });
    }
}
