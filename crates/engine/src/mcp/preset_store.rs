use std::{
    collections::{BTreeMap, HashSet},
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use holt_rpc::mcp::{PresetError, PresetSettings};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::value::RawValue;
use uuid::Uuid;

use super::presets::{self, CATALOG, Candidate, Credential, Installation, Preset};

const FILE_NAME: &str = "mcp-presets.json";
const VERSION: u64 = 1;

#[derive(Clone, Serialize)]
#[serde(untagged)]
enum Record {
    Known(Box<Installation>),
    Retired(Box<RawValue>),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Snapshot {
    schema_version: u64,
    #[serde(deserialize_with = "installations")]
    installations: BTreeMap<String, Record>,
}

fn installations<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<BTreeMap<String, Record>, D::Error> {
    struct Records;

    impl<'de> de::Visitor<'de> for Records {
        type Value = BTreeMap<String, Record>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("one installation per preset")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut records = BTreeMap::new();
            let mut identities = HashSet::new();
            while let Some(id) = map.next_key::<String>()? {
                if !super::config::valid_server_name(&id) || records.contains_key(&id) {
                    return Err(de::Error::custom("invalid preset id"));
                }
                let raw: &RawValue = map.next_value()?;
                if !raw.get().starts_with('{') {
                    return Err(de::Error::custom("expected an installation object"));
                }
                let record = if let Some(preset) = presets::find(&id) {
                    let installation: Installation =
                        serde_json::from_str(raw.get()).map_err(de::Error::custom)?;
                    if !installation.valid_for(preset)
                        || !identities.insert(installation.installation_id)
                    {
                        return Err(de::Error::custom("invalid installation"));
                    }
                    Record::Known(Box::new(installation))
                } else {
                    Record::Retired(raw.to_owned())
                };
                records.insert(id, record);
            }
            Ok(records)
        }
    }

    input.deserialize_map(Records)
}

impl Snapshot {
    fn get(&self, id: &str) -> Option<&Installation> {
        match self.installations.get(id)? {
            Record::Known(installation) => Some(installation.as_ref()),
            Record::Retired(_) => None,
        }
    }

    fn load(path: &Path) -> Result<Self, PresetError> {
        let mut file = match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    schema_version: VERSION,
                    installations: BTreeMap::new(),
                });
            }
            Ok(metadata) if metadata.is_file() => {
                File::open(path).map_err(|_| PresetError::StoreUnreadable)?
            }
            _ => return Err(PresetError::StoreUnreadable),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = file
                .metadata()
                .map_err(|_| PresetError::StoreUnreadable)?
                .permissions()
                .mode();
            if mode & 0o7777 != 0o600 {
                file.set_permissions(fs::Permissions::from_mode(0o600))
                    .map_err(|_| PresetError::StoreUnreadable)?;
            }
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|_| PresetError::StoreUnreadable)?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Header {
            schema_version: u64,
        }
        let header: Header =
            serde_json::from_slice(&bytes).map_err(|_| PresetError::StoreInvalid)?;
        if header.schema_version > VERSION {
            return Err(PresetError::StoreTooNew);
        }
        if header.schema_version != VERSION {
            return Err(PresetError::StoreInvalid);
        }
        serde_json::from_slice(&bytes).map_err(|_| PresetError::StoreInvalid)
    }
}

pub(super) struct PresetStore {
    path: PathBuf,
    state: Mutex<Result<Snapshot, PresetError>>,
    #[cfg(test)]
    pub(super) fault: Option<Fault>,
    #[cfg(test)]
    pub(super) writes: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Fault {
    Create,
    Write,
    Replace,
}

impl PresetStore {
    pub(super) fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(FILE_NAME);
        Self {
            state: Mutex::new(Snapshot::load(&path)),
            path,
            #[cfg(test)]
            fault: None,
            #[cfg(test)]
            writes: Default::default(),
        }
    }

    #[cfg(test)]
    fn settings(&self) -> PresetSettings {
        self.settings_at(chrono::Utc::now().timestamp() as u64)
    }

    pub(super) fn settings_at(&self, now: u64) -> PresetSettings {
        let guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let state = guard.as_ref();
        PresetSettings {
            presets: CATALOG
                .iter()
                .map(|preset| {
                    preset.view(state.ok().and_then(|snapshot| snapshot.get(preset.id)), now)
                })
                .collect(),
            preset_error: state.err().copied(),
        }
    }

    pub(super) fn identity(&self, id: &str) -> Result<Option<Uuid>, PresetError> {
        let guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let current = guard.as_ref().map_err(|error| *error)?;
        Ok(current.get(id).map(|record| record.installation_id))
    }

    pub(super) fn installation(
        &self,
        id: &str,
        expected: Uuid,
    ) -> Result<Installation, PresetError> {
        let guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let current = guard.as_ref().map_err(|error| *error)?;
        current
            .get(id)
            .filter(|record| record.installation_id == expected)
            .cloned()
            .ok_or(PresetError::StaleInstallation)
    }

    pub(super) fn install(
        &self,
        id: &str,
        expected: Option<Uuid>,
        candidate: Candidate,
    ) -> Result<Uuid, PresetError> {
        let installation_id = Uuid::new_v4();
        self.commit(id, expected, |preset, previous| {
            Ok(Some(Installation {
                installation_id,
                method: candidate.method,
                credential: candidate.credential,
                account_label: candidate.account_label,
                enabled: previous.as_ref().is_none_or(|record| record.enabled),
                disabled_tools: previous
                    .map(|record| record.disabled_tools)
                    .unwrap_or_default(),
                read_only: preset.read_only.map(|_| true),
            }))
        })?;
        Ok(installation_id)
    }

    pub(super) fn update(
        &self,
        id: &str,
        expected: Uuid,
        enabled: Option<bool>,
        disabled_tools: Option<Vec<String>>,
        read_only: Option<bool>,
    ) -> Result<(), PresetError> {
        if enabled.is_none() && disabled_tools.is_none() && read_only.is_none() {
            return Err(PresetError::InvalidParams);
        }
        self.commit(id, Some(expected), |preset, previous| {
            let mut record = previous.ok_or(PresetError::StaleInstallation)?;
            if read_only.is_some() && preset.read_only.is_none() {
                return Err(PresetError::InvalidParams);
            }
            if let Some(enabled) = enabled {
                record.enabled = enabled;
            }
            if let Some(mut names) = disabled_tools {
                names.sort_unstable();
                names.dedup();
                record.disabled_tools = names;
            }
            if let Some(read_only) = read_only {
                record.read_only = Some(read_only);
            }
            Ok(Some(record))
        })
    }

    pub(super) fn refresh(
        &self,
        id: &str,
        expected: Uuid,
        credential: Credential,
    ) -> Result<(), PresetError> {
        self.commit(id, Some(expected), |_, previous| {
            let mut record = previous.ok_or(PresetError::StaleInstallation)?;
            match (&record.credential, &credential) {
                (
                    Some(Credential::Oauth {
                        client_id,
                        client_secret,
                        scopes,
                        ..
                    }),
                    Credential::Oauth {
                        client_id: next_client,
                        client_secret: next_secret,
                        scopes: next_scopes,
                        ..
                    },
                ) if client_id == next_client
                    && client_secret == next_secret
                    && next_scopes.iter().all(|scope| scopes.contains(scope)) => {}
                _ => return Err(PresetError::InvalidParams),
            }
            record.credential = Some(credential);
            Ok(Some(record))
        })
    }

    pub(super) fn remove(&self, id: &str, expected: Uuid) -> Result<(), PresetError> {
        self.commit(id, Some(expected), |_, _| Ok(None))
    }

    fn commit(
        &self,
        id: &str,
        expected: Option<Uuid>,
        change: impl FnOnce(
            &'static Preset,
            Option<Installation>,
        ) -> Result<Option<Installation>, PresetError>,
    ) -> Result<(), PresetError> {
        let preset = presets::find(id).ok_or(PresetError::InvalidParams)?;
        let mut guard = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let current = guard.as_mut().map_err(|error| *error)?;
        let previous = current.get(id);
        if previous.map(|record| record.installation_id) != expected {
            return Err(PresetError::StaleInstallation);
        }
        let mut next = current.clone();
        if let Some(record) = change(preset, previous.cloned())? {
            if !record.valid_for(preset) {
                return Err(PresetError::InvalidParams);
            }
            next.installations
                .insert(id.into(), Record::Known(Box::new(record)));
        } else {
            next.installations.remove(id);
        }
        self.persist(&next).map_err(|_| PresetError::SaveFailed)?;
        *current = next;
        Ok(())
    }

    fn persist(&self, next: &Snapshot) -> io::Result<()> {
        #[cfg(test)]
        self.writes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = serde_json::to_vec_pretty(next)?;
        let parent = self.path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        #[cfg(test)]
        let parent = if self.fault == Some(Fault::Create) {
            self.path.as_path()
        } else {
            parent
        };
        let mut temp = tempfile::Builder::new()
            .prefix(".mcp-presets.")
            .tempfile_in(parent)?;
        #[cfg(test)]
        if self.fault == Some(Fault::Write) {
            temp.write_all(&bytes[..bytes.len() - 1])?;
            return Err(io::ErrorKind::WriteZero.into());
        }
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        let destination = self.path.as_path();
        #[cfg(test)]
        let destination = if self.fault == Some(Fault::Replace) {
            parent
        } else {
            destination
        };
        if holt_rpc::request_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        temp.persist(destination)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
