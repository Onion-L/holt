use std::sync::{Arc, Weak};

use holt_rpc::mcp::PresetError;
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::{McpPool, PoolState, presets::Installation};

type Refresh = OnceCell<Result<(), PresetError>>;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct AuthState {
    generation: u64,
    pub(super) error: Option<PresetError>,
    refreshing: Weak<Refresh>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Version {
    pub(super) installation_id: Uuid,
    generation: u64,
}

impl PoolState {
    pub(super) fn version(&self, installation_id: Uuid) -> Version {
        Version {
            installation_id,
            generation: self
                .auth
                .get(&installation_id)
                .map_or(0, |auth| auth.generation),
        }
    }

    pub(super) fn validate_version(&self, id: &str, version: Version) -> Result<(), PresetError> {
        if self.presets.identity(id)? != Some(version.installation_id)
            || self.version(version.installation_id) != version
        {
            return Err(PresetError::StaleInstallation);
        }
        Ok(())
    }

    fn invalidate(&mut self, id: &str, version: Version, error: Option<PresetError>) {
        self.auth.entry(version.installation_id).or_default().error = error;
        self.bump(id, version);
    }

    pub(super) fn bump(&mut self, id: &str, version: Version) {
        let auth = self.auth.entry(version.installation_id).or_default();
        auth.generation += 1;
        auth.refreshing = Weak::new();
        if !self.servers.get().contains_key(id) {
            self.connections.remove(id);
        }
    }
}

impl McpPool {
    pub(super) fn reject_authorization(&self, id: &str, version: Version) {
        let mut state = self.state();
        if state.validate_version(id, version).is_ok()
            && state
                .auth
                .get(&version.installation_id)
                .is_none_or(|auth| auth.refreshing.upgrade().is_none())
        {
            state.invalidate(id, version, Some(PresetError::AuthDenied));
        }
    }

    pub(super) async fn authorized(
        &self,
        id: &str,
        expected: Uuid,
        rejected: Option<Version>,
    ) -> Result<(Installation, Version, bool), PresetError> {
        let (installed, version, refresh) = {
            let mut state = self.state();
            let _ = state.refresh();
            state.check_identity(id, Some(expected))?;
            let installed = state.presets.installation(id, expected)?;
            let version = state.version(expected);
            let auth = state.auth.entry(expected).or_default();
            if let Some(code) = auth.error {
                return Err(code);
            }
            let active = auth.refreshing.upgrade();
            if active.is_none() && !installed.expired(self.now()) && rejected != Some(version) {
                return Ok((installed, version, rejected.is_some()));
            }
            if !installed.can_refresh() {
                return Err(PresetError::AuthExpired);
            }
            let refresh = active.unwrap_or_else(|| {
                let cell = Arc::new(OnceCell::new());
                auth.refreshing = Arc::downgrade(&cell);
                cell
            });
            (installed, version, refresh)
        };
        let result = refresh
            .get_or_init(|| async {
                let credential = installed
                    .credential
                    .as_ref()
                    .ok_or(PresetError::AuthExpired)?;
                let preset = super::presets::find(id).ok_or(PresetError::AuthDenied)?;
                let result = self.refresh_oauth(preset, credential).await;
                let mut state = self.state();
                state.validate_version(id, version)?;
                let result = result.and_then(|credential| {
                    state
                        .presets
                        .refresh(id, expected, credential)
                        .map_err(|code| match code {
                            PresetError::SaveFailed => PresetError::RefreshSaveFailed,
                            other => other,
                        })
                });
                match result {
                    Ok(()) => state.invalidate(id, version, None),
                    Err(
                        code @ (PresetError::AuthDenied
                        | PresetError::AuthExpired
                        | PresetError::PermissionDenied
                        | PresetError::RefreshSaveFailed),
                    ) => {
                        state.invalidate(id, version, Some(code));
                    }
                    Err(_) => {}
                }
                result
            })
            .await;
        (*result)?;
        let mut state = self.state();
        let _ = state.refresh();
        state.check_identity(id, Some(expected))?;
        if let Some(code) = state.auth.get(&expected).and_then(|auth| auth.error) {
            return Err(code);
        }
        Ok((
            state.presets.installation(id, expected)?,
            state.version(expected),
            true,
        ))
    }
}
