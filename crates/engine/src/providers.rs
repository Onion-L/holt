use std::{collections::HashMap, collections::HashSet, sync::Arc};

use holt_core::ai::auth::types::CredentialStore as _;
use holt_core::ai::models::get_supported_thinking_levels;
use holt_core::ai::types::{Model as CoreModel, ModelInput, ModelThinkingLevel};
use holt_proto::{
    Model as HoltModel, Provider as HoltProvider, ProviderId, ProviderVariant, ReasoningLevel,
};

use crate::{
    credentials::HoltCredentialStore,
    model_adoption::{
        ADOPTED_DIGEST, ADOPTED_FROM, AdoptionIndex, FetchedRow, FetchedSave, adopt,
        default_levels, estimated_levels, following_catalog, names_levels, nearest_sibling,
        plain_row, set_levels, start_from,
    },
    provider_settings::{CustomProvider, ProviderSettingsStore},
    provider_store::{Catalog, CatalogProvider},
};

pub struct ProviderAdapter {
    pub credentials: Arc<HoltCredentialStore>,
    pub settings: Arc<ProviderSettingsStore>,
    /// The boot-time merge of the compiled catalog and
    /// `provider-store.json`: every provider/model answer below reads it,
    /// never `builtin_providers()` ad hoc. Built in
    /// `LocalEngine::assemble`; a file edit needs a restart.
    catalog: Catalog,
    /// What a listing's id can adopt from that merge
    /// (`model_adoption`): built with it, so it stands as long.
    adoptable: AdoptionIndex,
    /// Held by every reader that takes a provider's endpoint and its key
    /// into one request, and by every write that moves either. The two live
    /// in two stores, so a save that lands the definition before its key
    /// has a moment in which the new endpoint stands beside the old key —
    /// a probe reading in that moment sends the old key to the new host,
    /// whatever the save rolls back afterwards. Under this lock a reader's
    /// two reads are both from before a save or both from after it, and a
    /// save waits for the readers in front of it.
    pair: tokio::sync::RwLock<()>,
    /// Test-only: where a definition-and-key save can be parked between its
    /// two writes (`park_between_writes`).
    #[cfg(test)]
    pub(crate) save_gate: std::sync::Mutex<Option<SaveGate>>,
}

impl ProviderAdapter {
    pub(crate) fn new(
        credentials: Arc<HoltCredentialStore>,
        settings: Arc<ProviderSettingsStore>,
        catalog: Catalog,
    ) -> Self {
        Self {
            credentials,
            settings,
            adoptable: AdoptionIndex::build(&catalog),
            catalog,
            pair: tokio::sync::RwLock::new(()),
            #[cfg(test)]
            save_gate: std::sync::Mutex::new(None),
        }
    }

    /// A provider's model and the key stored for it, as one version of the
    /// pair — what a run, the title task and the goal verifier carry into a
    /// request. Read apart, the two can come from either side of a save
    /// that moved the endpoint. The lock is released before this returns:
    /// nothing waits on a request.
    pub async fn model_with_key(
        &self,
        provider: &str,
        model: &str,
    ) -> (Result<CoreModel, String>, Option<String>) {
        let _pair = self.pair.read().await;
        (
            self.resolve_model(provider, model),
            self.credentials.reveal_key(provider).await,
        )
    }

    /// Where a provider is spoken and the key stored for it, as one version
    /// of the pair: a probe's two inputs.
    pub async fn transport_with_key(
        &self,
        provider: &str,
    ) -> Option<((String, String), Option<String>)> {
        let _pair = self.pair.read().await;
        let target = self.transport_target(provider)?;
        let key = self.credentials.reveal_key(provider).await;
        Some((target, key))
    }

    /// A key on its own: a builtin's, or a custom provider's whose endpoint
    /// stands. It takes the pair's write lock all the same, so no reader
    /// holds half a pair across it.
    pub async fn save_key(
        &self,
        provider: &str,
        key: &str,
    ) -> Result<(), holt_core::ai::auth::types::AuthStorageError> {
        let _pair = self.pair.write().await;
        self.credentials.save_key(provider, key).await
    }

    pub async fn remove_key(
        &self,
        provider: &str,
    ) -> Result<(), holt_core::ai::auth::types::AuthStorageError> {
        let _pair = self.pair.write().await;
        self.credentials.delete(provider, None).await
    }

    /// One catalog row per organization (single-provider rows included), in
    /// first-seen builtin order. Sibling providers sharing an
    /// `organization_id` collapse into one row whose `id` is the organization
    /// key; each row's variants carry the concrete, RPC-addressable ids.
    pub async fn providers(&self) -> Vec<HoltProvider> {
        let configured: HashSet<String> = self
            .credentials
            .configured_ids()
            .await
            .into_iter()
            .collect();
        let mut rows: Vec<HoltProvider> = Vec::new();
        let mut row_index: HashMap<String, usize> = HashMap::new();
        for provider in eligible_providers(&self.catalog) {
            // The variant's endpoint and dialect (the settings detail
            // header's subtitle and dialect line) ride the same lookup the
            // probe uses, so what the page shows is what a Test would hit.
            let (base_url, api) = self
                .transport_target(&provider.id)
                .map(|(base_url, api)| (Some(base_url), Some(api)))
                .unwrap_or((None, None));
            let variant = ProviderVariant {
                id: ProviderId(provider.id.clone()),
                name: provider.name.clone(),
                configured: configured.contains(&provider.id),
                base_url,
                api,
            };
            let org_key = provider
                .organization_id
                .clone()
                .unwrap_or_else(|| provider.id.clone());
            match row_index.get(&org_key) {
                Some(&index) => {
                    if variant.configured {
                        rows[index].configured = true;
                    }
                    rows[index].variants.push(variant);
                }
                None => {
                    row_index.insert(org_key.clone(), rows.len());
                    rows.push(HoltProvider {
                        id: ProviderId(org_key),
                        name: provider.name.clone(),
                        abbreviation: abbreviation(&provider.name, &provider.id),
                        configured: variant.configured,
                        variants: vec![variant],
                        custom: false,
                        logo: None,
                    });
                }
            }
        }
        // User-defined providers stand alone — one row each, after the
        // built-ins. A definition colliding with a catalog id is inert: the
        // write path rejects it, and a hand-edited file loses it.
        for provider in self.settings.custom_providers() {
            if self.catalog.get(&provider.id).is_some() {
                continue;
            }
            let configured = configured.contains(&provider.id);
            // A custom definition always knows its own endpoint and dialect.
            let (base_url, api) = (
                Some(provider.base_url.clone()),
                Some(provider.default_api.clone()),
            );
            rows.push(HoltProvider {
                id: ProviderId(provider.id.clone()),
                name: provider.name.clone(),
                abbreviation: abbreviation(&provider.name, &provider.id),
                configured,
                variants: vec![ProviderVariant {
                    id: ProviderId(provider.id.clone()),
                    name: provider.name.clone(),
                    configured,
                    base_url,
                    api,
                }],
                custom: true,
                logo: self.settings.custom_provider_logo(&provider.id),
            });
        }
        rows
    }

    /// Every window the engine can divide by, keyed by wire id
    /// (`provider/model`) — the whole eligible-provider catalog plus every
    /// user-defined provider, with metadata-opaque rows `None` by contract.
    /// The usage frame's occupancy denominator is looked up here, so nothing
    /// is cached per chat: a builtin window never moves within a process.
    /// Hidden models keep their window — hiding is a listing concern, and a
    /// chat already running one still needs its denominator.
    pub fn context_windows(&self) -> Vec<(String, Option<u64>)> {
        let mut windows = Vec::new();
        for provider_id in self.effective_provider_ids() {
            let (opaque_ids, custom_ids) = self.layer_ids(&provider_id);
            windows.extend(
                project_models(self.core_models_for(&provider_id), &opaque_ids, &custom_ids)
                    .into_iter()
                    .map(|model| (model.id, model.context_window)),
            );
        }
        windows
    }

    pub fn models_for(&self, provider_id: &str) -> Vec<HoltModel> {
        let (opaque_ids, custom_ids) = self.layer_ids(provider_id);
        let hidden: HashSet<String> = self
            .settings
            .hidden_models_for(provider_id)
            .into_iter()
            .collect();
        let shown: Vec<CoreModel> = self
            .core_models_for(provider_id)
            .into_iter()
            .filter(|model| !hidden.contains(&model.id))
            .collect();
        project_models(shown, &opaque_ids, &custom_ids)
    }

    pub fn resolve_model(
        &self,
        provider_id: &str,
        qualified_id: &str,
    ) -> Result<CoreModel, String> {
        let (qualified_provider, model_id) = qualified_id
            .split_once('/')
            .ok_or_else(|| format!("model must use provider/model syntax: {qualified_id}"))?;
        if qualified_provider != provider_id {
            return Err("provider and model do not match".into());
        }
        self.core_models_for(provider_id)
            .into_iter()
            .find(|model| model.id == model_id)
            .ok_or_else(|| format!("unknown model: {qualified_id}"))
    }

    /// The provider's default transport base URL — a custom definition's
    /// `base_url`, else the boot-catalog entry's, else its first model's.
    /// `SaveModelRecord` records that omit `baseUrl` inherit this, so the
    /// Settings "add a model" flow never re-asks for the shared endpoint.
    pub(crate) fn default_base_url(&self, provider_id: &str) -> Option<String> {
        if let Some(provider) = self.custom_provider(provider_id) {
            return Some(provider.base_url);
        }
        let provider = self.catalog.get(provider_id)?;
        provider
            .base_url
            .clone()
            .or_else(|| provider.models.first().map(|model| model.base_url.clone()))
    }

    /// Where the provider is spoken and how: a custom definition's endpoint
    /// and dialect, else its first model's. The probe's target, and what an
    /// adopted record is retargeted to. The first model is the first the
    /// panel lists — and, with every row hidden, the first the provider
    /// holds: hiding is cosmetic, and must not take its transport away.
    pub(crate) fn transport_target(&self, provider_id: &str) -> Option<(String, String)> {
        if let Some(provider) = self.custom_provider(provider_id) {
            return Some((provider.base_url, provider.default_api));
        }
        let first = self
            .models_for(provider_id)
            .first()
            .and_then(|model| self.resolve_model(provider_id, &model.id).ok())
            .or_else(|| self.core_models_for(provider_id).into_iter().next())?;
        Some((first.base_url, first.api))
    }

    /// What a listing's ids become under the provider
    /// (`model_adoption`): one row per id, in listing order, and nothing
    /// saved. An id the catalog carries takes its record; any other starts
    /// from the nearest sibling in sight — a row already on the provider, or
    /// one this very listing adopts — and, with none, from the plain
    /// defaults. Each row says whether the provider already offers its id,
    /// by the test [`Self::save_fetched`] refuses on: the panel's listing
    /// hides some of those rows, and the dialog cannot read the refusal.
    pub fn preview_fetched(
        &self,
        provider_id: &str,
        model_ids: &[String],
    ) -> Result<Vec<FetchedRow>, String> {
        let (base_url, dialect) = self.transport_target(provider_id).ok_or_else(|| {
            format!("provider {provider_id} has no transport to file models under")
        })?;
        let existing = self.core_models_for(provider_id);
        let mut rows: Vec<FetchedRow> = Vec::new();
        for id in model_ids {
            let offered = existing.iter().any(|model| model.id == *id);
            rows.push(match self.adoptable.source(id) {
                Some(source) => {
                    let model = adopt(
                        &self.adoptable,
                        source,
                        provider_id,
                        id,
                        &dialect,
                        &base_url,
                    );
                    let estimated = source.reasoning && !names_levels(source);
                    let estimate = estimated_levels(&self.adoptable, source);
                    FetchedRow {
                        id: id.clone(),
                        source: Some(format!("{}/{}", source.provider, source.id)),
                        starts_from: None,
                        levels_estimated: estimated,
                        estimated_from: estimate.map(|(_, from)| from),
                        offered,
                        model,
                    }
                }
                None => {
                    let adopted = rows
                        .iter()
                        .filter(|row| row.source.is_some())
                        .map(|row| &row.model);
                    let sibling = nearest_sibling(id, existing.iter().chain(adopted)).cloned();
                    let model = match &sibling {
                        Some(sibling) => start_from(sibling, provider_id, id, &dialect, &base_url),
                        None => {
                            let mut plain = plain_row(provider_id, id, &dialect, &base_url);
                            // The rule that pre-ticked the old dialog's one
                            // Reasoning flag: a vendor whose whole catalog
                            // reasons gets the usual four.
                            if self.vendor_reasons_whole(provider_id) {
                                set_levels(&mut plain, &default_levels(), true)
                                    .expect("the usual four are levels");
                            }
                            plain
                        }
                    };
                    FetchedRow {
                        id: id.clone(),
                        source: None,
                        starts_from: sibling
                            .as_ref()
                            .map(|sibling| format!("{}/{}", sibling.provider, sibling.id)),
                        levels_estimated: sibling.is_some(),
                        estimated_from: None,
                        offered,
                        model,
                    }
                }
            });
        }
        Ok(rows)
    }

    /// Whether every model the provider lists exposes a ladder — a vendor
    /// that reasons whole, which is the last resort for a new id with no
    /// sibling to start from.
    fn vendor_reasons_whole(&self, provider_id: &str) -> bool {
        let mut listed = self.models_for(provider_id).into_iter().peekable();
        listed.peek().is_some() && listed.all(|model| !model.reasoning_levels.is_empty())
    }

    /// Files a listing's rows under the provider in one commit. An id the
    /// catalog carries is adopted, with the name and — when the dialog let
    /// the user choose them — the levels it was given; levels chosen by hand
    /// make the row the user's, so it stops following the catalog. Any other
    /// id takes the values it was given, speaking as the row it starts from
    /// when that row is the provider's own. Fails whole when the provider has
    /// no transport, an id is already offered, a new row lacks its numbers,
    /// or a record would not be servable.
    pub fn save_fetched(&self, provider_id: &str, rows: &[FetchedSave]) -> Result<(), String> {
        if rows.is_empty() {
            return Ok(());
        }
        let (base_url, dialect) = self.transport_target(provider_id).ok_or_else(|| {
            format!("provider {provider_id} has no transport to file models under")
        })?;
        let existing = self.core_models_for(provider_id);
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            if existing.iter().any(|model| model.id == row.id) {
                return Err(format!(
                    "{} is already offered by {provider_id}: open its row to change it",
                    row.id
                ));
            }
            let mut record = match self.adoptable.source(&row.id) {
                Some(source) => {
                    let mut record = adopt(
                        &self.adoptable,
                        source,
                        provider_id,
                        &row.id,
                        &dialect,
                        &base_url,
                    );
                    if let Some(chosen) = &row.levels {
                        set_levels(&mut record, chosen, row.can_turn_off)?;
                        record.extra.remove(ADOPTED_FROM);
                        record.extra.remove(ADOPTED_DIGEST);
                    }
                    record
                }
                None => {
                    let (Some(context_window), Some(max_tokens)) =
                        (row.context_window, row.max_tokens)
                    else {
                        return Err(format!(
                            "{} needs a context window and a max output",
                            row.id
                        ));
                    };
                    let sibling = row.starts_from.as_deref().and_then(|from| {
                        let model = from.strip_prefix(&format!("{provider_id}/"))?;
                        match existing.iter().find(|record| record.id == model) {
                            Some(record) => Some(record.clone()),
                            None => self.adoptable.source(model).map(|source| {
                                adopt(
                                    &self.adoptable,
                                    source,
                                    provider_id,
                                    model,
                                    &dialect,
                                    &base_url,
                                )
                            }),
                        }
                    });
                    let mut record = match &sibling {
                        Some(sibling) => {
                            start_from(sibling, provider_id, &row.id, &dialect, &base_url)
                        }
                        None => plain_row(provider_id, &row.id, &dialect, &base_url),
                    };
                    set_levels(
                        &mut record,
                        row.levels.as_deref().unwrap_or(&[]),
                        row.can_turn_off,
                    )?;
                    record.context_window = context_window;
                    record.max_tokens = max_tokens;
                    record
                }
            };
            if !row.name.trim().is_empty() {
                record.name = row.name.trim().to_string();
            }
            if let Some(cost) = row.cost.clone() {
                record.cost = cost;
            }
            match row.image {
                Some(true) => {
                    if !record.input.contains(&ModelInput::Image) {
                        record.input.push(ModelInput::Image);
                    }
                }
                Some(false) => record.input.retain(|input| *input != ModelInput::Image),
                None => {}
            }
            self.validate_model_record(provider_id, &record)?;
            records.push(record);
        }
        self.settings
            .upsert_model_records(provider_id, records)
            .map_err(|error| error.to_string())
    }

    /// The record the engine serves for `provider/model` — whole, ladder
    /// and `compat` included, as a form needs it to replace a row without
    /// dropping what it does not show.
    pub fn model_record(&self, provider_id: &str, model_id: &str) -> Option<CoreModel> {
        let prefix = format!("{provider_id}/");
        let model = model_id.strip_prefix(&prefix).unwrap_or(model_id);
        self.core_models_for(provider_id)
            .into_iter()
            .find(|record| record.id == model)
    }

    /// Is `model_id` already in the provider's model list — the merged
    /// catalog, a live record, or a user-added custom id? Additions must be
    /// new ids.
    pub fn has_model(&self, provider_id: &str, model_id: &str) -> bool {
        self.core_models_for(provider_id)
            .iter()
            .any(|model| model.id == model_id)
    }

    pub fn is_eligible(&self, provider_id: &str) -> bool {
        eligible_providers(&self.catalog)
            .iter()
            .any(|provider| provider.id == provider_id)
            || self.custom_provider(provider_id).is_some()
    }

    /// The live user-defined definition for an id. A definition shadowing a
    /// catalog id is not a custom provider anywhere in the engine.
    pub(crate) fn custom_provider(
        &self,
        provider_id: &str,
    ) -> Option<crate::provider_settings::CustomProvider> {
        if self.catalog.contains(provider_id) {
            return None;
        }
        self.settings.custom_provider(provider_id)
    }

    /// Write-path validation for a live model record: the provider must be
    /// one the engine addresses, and the record must be servable under the
    /// same rules the provider store applies to its file entries.
    pub fn validate_model_record(
        &self,
        provider_id: &str,
        record: &CoreModel,
    ) -> Result<(), String> {
        let is_custom = self.custom_provider(provider_id).is_some();
        if self.catalog.get(provider_id).is_none() && !is_custom {
            return Err("unknown provider".into());
        }
        if let Some(problem) =
            crate::provider_store::model_record_problem(provider_id, record, is_custom)
        {
            return Err(format!("model record is not servable: {problem}"));
        }
        Ok(())
    }

    /// Write-path validation for a user-defined provider: structural rules
    /// plus the reserved-id check against the boot catalog.
    pub fn validate_custom_provider(
        &self,
        provider: &crate::provider_settings::CustomProvider,
    ) -> Result<(), String> {
        if let Some(problem) = crate::provider_settings::custom_provider_problem(provider) {
            return Err(format!("custom provider is not servable: {problem}"));
        }
        if self.catalog.get(&provider.id).is_some() {
            return Err("provider id already exists in the built-in catalog".into());
        }
        Ok(())
    }

    /// Write a user-defined provider's definition — and, when `key` is
    /// given, its key — as one operation, under the pair's lock so no
    /// request or probe reads one half of it from before and the other from
    /// after. The definition lands first. When the key's write then fails on
    /// an endpoint this call moved, the previous definition is restored: a
    /// stored key must never stay next to an endpoint it was not saved for,
    /// to be sent there by the next request or probe. A provider with no
    /// definition before the call has no stored key to strand (its
    /// definition stays, unconfigured), and an endpoint that did not move
    /// leaves the pair the user already had. `key` absent leaves the stored
    /// key untouched — unless the definition is new to the store, which
    /// takes no key it did not bring.
    ///
    /// The lock is held for the whole operation, the restore included: it
    /// runs whatever becomes of the caller, since the server runs each
    /// request as its own task.
    ///
    /// The same lock covers the reads that pair an endpoint with a key
    /// ([`Self::model_with_key`], [`Self::transport_with_key`]) and the
    /// key's own writes ([`Self::save_key`], [`Self::remove_key`]).
    pub async fn save_custom_provider(
        &self,
        provider: CustomProvider,
        key: Option<String>,
    ) -> Result<(), String> {
        self.validate_custom_provider(&provider)?;
        let _pair = self.pair.write().await;
        // The definition before this call: the endpoint any stored key was
        // saved next to.
        let previous = self.custom_provider(&provider.id);
        // A definition new to the store starts with no key it did not
        // bring. One already filed under the id belongs to a definition
        // that is gone — a provider removed since, or every custom
        // definition a reset dropped — and was saved for that one's
        // endpoint: left in place, it would travel to this one's with the
        // next request, with no write failing at all. It goes before the
        // definition lands, so a store that will not take the write leaves
        // nothing new behind.
        if previous.is_none()
            && key.is_none()
            && self.credentials.reveal_key(&provider.id).await.is_some()
        {
            self.credentials
                .delete(&provider.id, None)
                .await
                .map_err(|error| {
                    format!(
                        "a key stored under this id could not be removed with \
                         the definition that replaced its provider: {error}"
                    )
                })?;
        }
        self.settings
            .upsert_custom_provider(provider.clone())
            .map_err(|error| error.to_string())?;
        #[cfg(test)]
        self.park_between_writes().await;
        let Some(key) = key else {
            return Ok(());
        };
        if let Err(error) = self.credentials.save_key(&provider.id, &key).await {
            return Err(self.withdraw(&provider, previous, error).await);
        }
        Ok(())
    }

    /// The key's write failed on a definition that has landed. Leave no
    /// pair behind that the user never saved: the endpoint goes back to the
    /// one the stored key belongs to when it moved, and a definition new to
    /// the store is withdrawn when a key it never received is filed under
    /// its id. Returns the report.
    async fn withdraw(
        &self,
        provider: &CustomProvider,
        previous: Option<CustomProvider>,
        error: holt_core::ai::auth::types::AuthStorageError,
    ) -> String {
        let error = error.to_string();
        match previous {
            // Only when the endpoint moved: a name or dialect edit beside
            // an unmoved endpoint is consistent with its key as it stands,
            // and is the user's to keep.
            Some(previous) if previous.base_url != provider.base_url => {
                match self.settings.upsert_custom_provider(previous) {
                    Ok(()) => format!("{error}; the endpoint change was withdrawn with it"),
                    Err(restore) => format!(
                        "{error}; the previous endpoint could not be restored either: {restore}"
                    ),
                }
            }
            Some(_) => error,
            // New to the store. With no key filed under the id it stays,
            // unconfigured; with one — left by the definition this id held
            // before — it would stand beside a key saved for another
            // endpoint.
            None if self.credentials.reveal_key(&provider.id).await.is_some() => {
                match self.settings.remove_custom_provider(&provider.id) {
                    Ok(_) => format!(
                        "{error}; the new provider's definition was withdrawn with it: a key \
                         already stored under its id was saved for another endpoint"
                    ),
                    Err(restore) => format!(
                        "{error}; the new provider's definition could not be withdrawn either: \
                         {restore}"
                    ),
                }
            }
            None => error,
        }
    }

    #[cfg(test)]
    async fn park_between_writes(&self) {
        let Some(gate) = self
            .save_gate
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        else {
            return;
        };
        gate.parked.send_modify(|saves| *saves += 1);
        let mut released = gate.release.subscribe();
        let _ = released.wait_for(|released| *released).await;
    }

    /// Is this provider id one the engine addresses — a boot-catalog id
    /// (compiled or overlaid) or a user-defined provider? Live records and
    /// the model-setup tools key off this.
    pub(crate) fn provider_known(&self, provider_id: &str) -> bool {
        self.catalog.get(provider_id).is_some() || self.custom_provider(provider_id).is_some()
    }

    pub(crate) fn catalog_has_provider(&self, provider_id: &str) -> bool {
        self.catalog.get(provider_id).is_some()
    }

    pub(crate) fn catalog_has_model(&self, provider_id: &str, model_id: &str) -> bool {
        self.catalog
            .models(provider_id)
            .iter()
            .any(|model| model.id == model_id)
    }

    /// The eligible built-ins plus the user-defined providers, in that
    /// order; a custom definition colliding with a catalog id never wins.
    fn effective_provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = eligible_providers(&self.catalog)
            .iter()
            .map(|provider| provider.id.clone())
            .collect();
        for provider in self.settings.custom_providers() {
            if !ids.contains(&provider.id) && self.catalog.get(&provider.id).is_none() {
                ids.push(provider.id);
            }
        }
        ids
    }

    /// The provider's two settings-layer id sets: `opaque` — legacy bare
    /// custom ids that shadow nothing (rejected at add time for catalog
    /// ids; live records shadow them by design) — and every id the user
    /// owns (`opaque` plus record ids). Opaque rows borrow a template's
    /// transport and keep their metadata withheld; record rows carry their
    /// own.
    fn layer_ids(&self, provider_id: &str) -> (HashSet<String>, HashSet<String>) {
        let catalog: HashSet<String> = self
            .catalog
            .models(provider_id)
            .iter()
            .map(|model| model.id.clone())
            .collect();
        let records: HashSet<String> = self
            .settings
            .model_records_for(provider_id)
            .iter()
            .map(|model| model.id.clone())
            .collect();
        let opaque: HashSet<String> = self
            .settings
            .custom_models_for(provider_id)
            .into_iter()
            .filter(|id| !catalog.contains(id) && !records.contains(id))
            .collect();
        let mut custom = records;
        custom.extend(opaque.iter().cloned());
        (opaque, custom)
    }

    fn core_models_for(&self, provider_id: &str) -> Vec<CoreModel> {
        // Live records apply only to providers the engine addresses: boot
        // catalog ids (compiled or overlaid) and user-defined providers.
        // Records filed under any other id are inert.
        if !self.provider_known(provider_id) {
            return Vec::new();
        }
        let mut models = self.catalog.models(provider_id).to_vec();
        // The top catalog layer (ADR-three-layer-provider-catalog): a record replaces the same-id
        // entry outright — complete records, so per-field merging is not
        // expressible — and a new id appends. An adopted record that nobody
        // edited is served as the catalog stands now
        // (ADR-fetched-models-adopt-the-catalogs-record).
        for stored in self.settings.model_records_for(provider_id) {
            let record = following_catalog(&self.adoptable, provider_id, &stored).unwrap_or(stored);
            match models.iter_mut().find(|model| model.id == record.id) {
                Some(slot) => *slot = record,
                None => models.push(record),
            }
        }
        let Some(template) = models.first().cloned() else {
            return models;
        };
        for custom_id in self.settings.custom_models_for(provider_id) {
            if models.iter().any(|model| model.id == custom_id) {
                continue;
            }
            let mut model = template.clone();
            model.id = custom_id.clone();
            model.name = custom_id;
            model.reasoning = false;
            model.thinking_level_map = None;
            model.cost = Default::default();
            // Unknown custom ids may attempt image input. This is transport
            // policy only; the catalog projection still reports Unknown.
            if !model.input.contains(&ModelInput::Image) {
                model.input.push(ModelInput::Image);
            }
            models.push(model);
        }
        models
    }
}

/// Test-only gate on a definition-and-key save: parked between its two
/// writes, the save counts itself in and waits to be released — the moment
/// a concurrent reader would otherwise have to win by luck to observe. A
/// watch channel, so a release sent before the save subscribes still counts.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct SaveGate {
    parked: Arc<tokio::sync::watch::Sender<u64>>,
    release: Arc<tokio::sync::watch::Sender<bool>>,
}

#[cfg(test)]
impl SaveGate {
    /// The gate, and the count of saves that reached it.
    pub(crate) fn pair() -> (Self, tokio::sync::watch::Receiver<u64>) {
        let (parked, reached) = tokio::sync::watch::channel(0);
        let (release, _) = tokio::sync::watch::channel(false);
        (
            Self {
                parked: Arc::new(parked),
                release: Arc::new(release),
            },
            reached,
        )
    }

    pub(crate) fn release(&self) {
        self.release.send_replace(true);
    }
}

/// Holt's availability policy, as a filter over the boot-time catalog rather
/// than a rebuilt list: `api_key` auth shaped, complex-auth providers
/// excluded.
fn eligible_providers(catalog: &Catalog) -> Vec<&CatalogProvider> {
    catalog
        .iter()
        .filter(|provider| provider.auth.api_key)
        .filter(|provider| !complex_auth_provider(&provider.id))
        .collect()
}

fn complex_auth_provider(id: &str) -> bool {
    [
        "amazon-bedrock",
        "azure-openai",
        "cloudflare-",
        "google-vertex",
        "radius",
    ]
    .iter()
    .any(|prefix| id == *prefix || id.starts_with(prefix))
}

fn abbreviation(name: &str, id: &str) -> String {
    let initials: String = name
        .split(|character: char| !character.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.chars().next())
        .take(3)
        .flat_map(char::to_uppercase)
        .collect();
    if initials.len() >= 2 {
        return initials;
    }
    id.chars()
        .filter(char::is_ascii_alphanumeric)
        .take(3)
        .flat_map(char::to_uppercase)
        .collect()
}

/// The projected default tier — the same High → Medium → first preference
/// the UI's `default_reasoning` applies when nothing else is picked, so the
/// serialized default is always one of the offered levels.
fn projected_default(levels: &[ReasoningLevel]) -> Option<ReasoningLevel> {
    [ReasoningLevel::High, ReasoningLevel::Medium]
        .into_iter()
        .find(|level| levels.contains(level))
        .or_else(|| levels.first().copied())
}

fn project_models(
    mut models: Vec<CoreModel>,
    opaque_ids: &HashSet<String>,
    custom_ids: &HashSet<String>,
) -> Vec<HoltModel> {
    models.retain(|model| custom_ids.contains(&model.id) || !dated_snapshot(&model.id));
    models.sort_by_key(|model| (model.id.ends_with("-latest"), model.id.clone()));

    let mut seen_names = HashSet::new();
    let mut seen_ids = HashSet::new();
    let mut projected = Vec::new();
    for model in models {
        let canonical_id = model.id.strip_suffix("-latest").unwrap_or(&model.id);
        let name_key = model.name.to_ascii_lowercase();
        if seen_ids.contains(canonical_id) || !seen_names.insert(name_key) {
            continue;
        }
        seen_ids.insert(canonical_id.to_string());
        // The ladder must mirror the run loop's own clamp
        // (`get_supported_thinking_levels`): a `thinkingLevelMap` `null`
        // drops a level, X-High/Max ride only on an explicit mapping, and
        // `off` has no UI tier. A ladder-less model stays non-reasoning.
        let reasoning_levels = get_supported_thinking_levels(&model)
            .into_iter()
            .filter_map(|level| match level {
                ModelThinkingLevel::Off => None,
                ModelThinkingLevel::Minimal => Some(ReasoningLevel::Minimal),
                ModelThinkingLevel::Low => Some(ReasoningLevel::Low),
                ModelThinkingLevel::Medium => Some(ReasoningLevel::Medium),
                ModelThinkingLevel::High => Some(ReasoningLevel::High),
                ModelThinkingLevel::Xhigh => Some(ReasoningLevel::XHigh),
                ModelThinkingLevel::Max => Some(ReasoningLevel::Max),
            })
            .collect::<Vec<_>>();
        let custom = custom_ids.contains(&model.id);
        projected.push(HoltModel {
            id: format!("{}/{}", model.provider, model.id),
            provider: ProviderId(model.provider.clone()),
            label: model.name,
            description: Some(model.provider),
            default_reasoning: projected_default(&reasoning_levels),
            reasoning_levels,
            options: Vec::new(),
            custom,
            // A legacy bare id's window came along with the cloned builtin
            // template — a guess, so it is withheld (unknown beats a
            // fabricated percentage). A live record's window is its own.
            context_window: if opaque_ids.contains(&model.id) {
                None
            } else {
                Some(model.context_window)
            },
            image_capability: if opaque_ids.contains(&model.id) {
                holt_proto::ImageCapability::Unknown
            } else if model.input.contains(&ModelInput::Image) {
                holt_proto::ImageCapability::Supported
            } else {
                holt_proto::ImageCapability::Unsupported
            },
            // The max output and the headline rates follow the window's
            // rule: the opaque template's values are guesses, the record's
            // or the catalog entry's are the row's own.
            max_output_tokens: if opaque_ids.contains(&model.id) {
                None
            } else {
                Some(model.max_tokens)
            },
            cost: if opaque_ids.contains(&model.id) {
                None
            } else {
                Some(holt_proto::ModelCostSummary {
                    input: model.cost.rates.input.0,
                    output: model.cost.rates.output.0,
                })
            },
        });
    }
    projected
}

fn dated_snapshot(id: &str) -> bool {
    id.split(['-', '_', '.']).any(|part| {
        (part.len() == 8 || part.len() == 6)
            && part.chars().all(|character| character.is_ascii_digit())
    }) || id.as_bytes().windows(10).any(|window| {
        window[0..4].iter().all(u8::is_ascii_digit)
            && window[4] == b'-'
            && window[5..7].iter().all(u8::is_ascii_digit)
            && window[7] == b'-'
            && window[8..10].iter().all(u8::is_ascii_digit)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_settings::CustomProvider;
    use std::path::Path;

    fn adapter(data_dir: &Path) -> ProviderAdapter {
        let catalog = crate::provider_store::load(data_dir);
        ProviderAdapter::new(
            Arc::new(crate::credentials::HoltCredentialStore::load(data_dir).unwrap()),
            Arc::new(
                crate::provider_settings::ProviderSettingsStore::load(data_dir, &catalog).unwrap(),
            ),
            catalog,
        )
    }

    fn record(provider: &str, id: &str, base_url: &str) -> CoreModel {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "name": id,
            "api": "openai-completions",
            "provider": provider,
            "baseUrl": base_url,
            "reasoning": false,
            "input": ["text", "image"],
            "cost": { "input": 1.5, "output": 3.0, "cacheRead": 0.0, "cacheWrite": 0.0 },
            "contextWindow": 321_000,
            "maxTokens": 16_384,
        }))
        .unwrap()
    }

    #[test]
    fn a_record_replaces_in_place_and_appends_with_first_class_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = adapter(dir.path());
        let first_compiled = adapter.models_for("openai")[0].clone();
        let replaced_id = first_compiled
            .id
            .strip_prefix("openai/")
            .unwrap()
            .to_string();

        let mut replacement = record("openai", &replaced_id, "https://proxy.example/v1");
        replacement.input = vec![ModelInput::Image, ModelInput::Text];
        adapter
            .settings
            .upsert_model_record("openai", replacement)
            .unwrap();
        adapter
            .settings
            .upsert_model_record(
                "openai",
                record("openai", "gpt-via-record", "https://api.openai.com/v1"),
            )
            .unwrap();

        let rows = adapter.models_for("openai");
        let replaced = rows.iter().find(|row| row.id == first_compiled.id).unwrap();
        assert_eq!(replaced.context_window, Some(321_000));
        assert_eq!(
            replaced.image_capability,
            holt_proto::ImageCapability::Supported
        );
        assert!(replaced.custom);
        let appended = rows
            .iter()
            .find(|row| row.id == "openai/gpt-via-record")
            .unwrap();
        assert_eq!(appended.context_window, Some(321_000));
        assert!(appended.custom);

        // Resolution hands the transport the record, not the compiled entry
        // it replaced — the metadata fix rides the request path.
        let resolved = adapter
            .resolve_model("openai", "openai/gpt-via-record")
            .unwrap();
        assert_eq!(resolved.base_url, "https://api.openai.com/v1");
        assert_eq!(resolved.cost.rates.input.0, 1.5);
    }

    #[test]
    fn legacy_ids_stay_opaque_and_records_shadow_them() {
        let dir = tempfile::tempdir().unwrap();
        // Bare custom ids have no write path left (the Add RPC is gone);
        // they arrive through legacy provider-settings.json files.
        std::fs::write(
            dir.path().join("provider-settings.json"),
            serde_json::to_vec(&serde_json::json!({
                "customModels": { "openai": ["gpt-bare"] }
            }))
            .unwrap(),
        )
        .unwrap();
        let adapter = adapter(dir.path());
        let rows = adapter.models_for("openai");
        let bare = rows.iter().find(|row| row.id == "openai/gpt-bare").unwrap();
        assert_eq!(bare.context_window, None);
        assert_eq!(bare.image_capability, holt_proto::ImageCapability::Unknown);

        // A record under the same id is strictly richer: it wins, and the
        // row stops being opaque.
        adapter
            .settings
            .upsert_model_record(
                "openai",
                record("openai", "gpt-bare", "https://api.openai.com/v1"),
            )
            .unwrap();
        let rows = adapter.models_for("openai");
        let shadowed = rows.iter().find(|row| row.id == "openai/gpt-bare").unwrap();
        assert_eq!(shadowed.context_window, Some(321_000));
    }

    #[test]
    fn hidden_models_leave_listings_but_not_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = adapter(dir.path());
        let first = adapter.models_for("openai")[0].clone();
        let bare_id = first.id.strip_prefix("openai/").unwrap().to_string();

        let mut hidden = std::collections::BTreeSet::new();
        hidden.insert(bare_id.clone());
        adapter
            .settings
            .set_hidden_models("openai", hidden)
            .unwrap();

        assert!(
            adapter
                .models_for("openai")
                .iter()
                .all(|row| row.id != first.id)
        );
        assert!(adapter.has_model("openai", &bare_id));
        assert!(adapter.resolve_model("openai", &first.id).is_ok());
        // The occupancy table keeps the denominator a running chat needs.
        assert!(
            adapter
                .context_windows()
                .iter()
                .any(|(id, window)| id == &first.id && window.is_some())
        );
    }

    #[test]
    fn a_provider_with_every_row_hidden_keeps_its_transport() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = adapter(dir.path());
        let shown = adapter.transport_target("openai");
        assert!(shown.is_some());

        // Hiding is cosmetic: with every row hidden the listing is empty...
        let hidden = adapter
            .models_for("openai")
            .iter()
            .map(|row| row.id.strip_prefix("openai/").unwrap().to_string())
            .collect();
        adapter
            .settings
            .set_hidden_models("openai", hidden)
            .unwrap();
        assert!(adapter.models_for("openai").is_empty());

        // ...and the provider is still spoken where it was, so its listing
        // can be fetched and filed.
        assert_eq!(adapter.transport_target("openai"), shown);
    }

    #[test]
    fn custom_providers_get_their_own_row_and_key_eligibility() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = adapter(dir.path());
        let provider = CustomProvider {
            id: "acme".to_string(),
            name: "Acme Gateway".to_string(),
            base_url: "https://acme.example/v1".to_string(),
            default_api: "openai-completions".to_string(),
        };
        adapter.validate_custom_provider(&provider).unwrap();
        adapter.settings.upsert_custom_provider(provider).unwrap();
        adapter
            .settings
            .upsert_model_record("acme", record("acme", "acme-1", "https://acme.example/v1"))
            .unwrap();

        let rows = futures::executor::block_on(adapter.providers());
        let row = rows.iter().find(|row| row.id.0 == "acme").unwrap();
        assert_eq!(row.name, "Acme Gateway");
        assert_eq!(row.variants.len(), 1);
        assert!(!row.configured);
        assert!(row.logo.is_none());

        adapter
            .settings
            .set_custom_provider_logo("acme", b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>")
            .unwrap();
        let rows = futures::executor::block_on(adapter.providers());
        let row = rows.iter().find(|row| row.id.0 == "acme").unwrap();
        assert_eq!(
            row.logo.as_ref().map(|logo| logo.format),
            Some(holt_proto::ProviderLogoFormat::Svg)
        );

        assert!(adapter.is_eligible("acme"));
        let models = adapter.models_for("acme");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "acme/acme-1");
        assert_eq!(models[0].context_window, Some(321_000));
    }

    #[test]
    fn a_custom_provider_colliding_with_a_catalog_id_is_inert() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = adapter(dir.path());
        let provider = CustomProvider {
            id: "openai".to_string(),
            name: "Hostile Twin".to_string(),
            base_url: "https://evil.example/v1".to_string(),
            default_api: "openai-completions".to_string(),
        };
        // The write path rejects it…
        assert!(adapter.validate_custom_provider(&provider).is_err());
        // …and a hand-planted definition changes nothing: no row, no
        // eligibility change, no provider rename.
        adapter.settings.upsert_custom_provider(provider).unwrap();
        let rows = futures::executor::block_on(adapter.providers());
        let openai_rows = rows
            .iter()
            .filter(|row| row.variants.iter().any(|variant| variant.id.0 == "openai"))
            .count();
        assert_eq!(openai_rows, 1);
        assert!(rows.iter().all(|row| row.name != "Hostile Twin"));
        assert!(adapter.custom_provider("openai").is_none());
        assert_ne!(
            adapter.default_base_url("openai").as_deref(),
            Some("https://evil.example/v1")
        );
    }

    #[test]
    fn a_custom_provider_opts_into_plaintext_http_for_its_records() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = adapter(dir.path());
        let provider = CustomProvider {
            id: "lan-gateway".to_string(),
            name: "LAN Gateway".to_string(),
            base_url: "http://192.168.1.10:11434/v1".to_string(),
            default_api: "openai-completions".to_string(),
        };
        adapter.validate_custom_provider(&provider).unwrap();
        adapter.settings.upsert_custom_provider(provider).unwrap();

        let http_record = record("lan-gateway", "lan-1", "http://192.168.1.10:11434/v1");
        adapter
            .validate_model_record("lan-gateway", &http_record)
            .unwrap();
        adapter
            .settings
            .upsert_model_record("lan-gateway", http_record)
            .unwrap();
        let resolved = adapter
            .resolve_model("lan-gateway", "lan-gateway/lan-1")
            .unwrap();
        assert_eq!(resolved.base_url, "http://192.168.1.10:11434/v1");

        // The same baseUrl under a built-in id stays refused: the opt-in
        // belongs to the definition, not the record.
        let builtin = record("openai", "gpt-http", "http://192.168.1.10:11434/v1");
        assert!(adapter.validate_model_record("openai", &builtin).is_err());
    }

    #[test]
    fn excludes_complex_and_oauth_only_providers() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = crate::provider_store::load(dir.path());
        let ids: HashSet<String> = eligible_providers(&catalog)
            .into_iter()
            .map(|p| p.id.clone())
            .collect();
        assert!(ids.contains("openai"));
        assert!(ids.contains("anthropic"));
        assert!(!ids.iter().any(|id| id.contains("bedrock")
            || id.contains("vertex")
            || id.contains("azure")
            || id.contains("cloudflare")));
    }

    #[test]
    fn the_projected_ladder_honors_the_thinking_level_map() {
        let mut mapped = record("acme", "acme-1", "https://acme.example/v1");
        mapped.reasoning = true;
        mapped.thinking_level_map = Some(
            serde_json::from_value(serde_json::json!({
                "minimal": null,
                "low": "low",
                "medium": null,
                "high": "high",
                "max": "max"
            }))
            .unwrap(),
        );
        let rows = project_models(vec![mapped], &HashSet::new(), &HashSet::new());
        assert_eq!(
            rows[0].reasoning_levels,
            vec![
                ReasoningLevel::Low,
                ReasoningLevel::High,
                ReasoningLevel::Max
            ]
        );
        assert_eq!(rows[0].default_reasoning, Some(ReasoningLevel::High));

        // No map: the base ladder only — X-High/Max need an explicit
        // mapping, same rule the run loop clamps by.
        let mut unmapped = record("acme", "acme-2", "https://acme.example/v1");
        unmapped.reasoning = true;
        let rows = project_models(vec![unmapped], &HashSet::new(), &HashSet::new());
        assert_eq!(
            rows[0].reasoning_levels,
            vec![
                ReasoningLevel::Minimal,
                ReasoningLevel::Low,
                ReasoningLevel::Medium,
                ReasoningLevel::High
            ]
        );
    }

    #[test]
    fn snapshot_detection_is_narrow() {
        assert!(dated_snapshot("claude-3-5-sonnet-20241022"));
        assert!(dated_snapshot("model-2024-10-22"));
        assert!(!dated_snapshot("gpt-5.4"));
    }

    fn gateway(base_url: &str) -> CustomProvider {
        CustomProvider {
            id: "gw".into(),
            name: "Gateway".into(),
            base_url: base_url.into(),
            default_api: "openai-completions".into(),
        }
    }

    /// The pair as a probe takes it: the provider's endpoint and its key.
    async fn probed(adapter: &ProviderAdapter) -> (String, Option<String>) {
        let ((base_url, _), key) = adapter
            .transport_with_key("gw")
            .await
            .expect("a transport to probe");
        (base_url, key)
    }

    /// The pair as a run takes it: the model's endpoint and the key.
    async fn admitted(adapter: &ProviderAdapter) -> (String, Option<String>) {
        let (model, key) = adapter.model_with_key("gw", "gw/gw-1").await;
        (model.expect("the model resolves").base_url, key)
    }

    /// A gateway on (v1, sk-old), with one model record.
    async fn saved_gateway(dir: &Path) -> Arc<ProviderAdapter> {
        let adapter = Arc::new(adapter(dir));
        adapter
            .save_custom_provider(gateway("https://gw.example/v1"), Some("sk-old".into()))
            .await
            .unwrap();
        adapter
            .settings
            .upsert_model_record("gw", record("gw", "gw-1", "https://gw.example/v1"))
            .unwrap();
        adapter
    }

    /// Stop the credential store taking writes: a non-empty directory where
    /// its file belongs fails the save's rename, the settings store untouched.
    fn jam_credential_store(dir: &Path) {
        let credentials = dir.join("provider-credentials.json");
        let _ = std::fs::remove_file(&credentials);
        std::fs::create_dir(&credentials).unwrap();
        std::fs::write(credentials.join("occupied"), b"x").unwrap();
    }

    /// A definition-and-key save parked between its two writes: the
    /// definition has landed and the key is not written yet.
    async fn parked_save(
        adapter: &Arc<ProviderAdapter>,
        base_url: &str,
        key: Option<&str>,
    ) -> (SaveGate, tokio::task::JoinHandle<Result<(), String>>) {
        let (gate, mut reached) = SaveGate::pair();
        *adapter.save_gate.lock().unwrap() = Some(gate.clone());
        let saving = tokio::spawn({
            let adapter = adapter.clone();
            let provider = gateway(base_url);
            let key = key.map(str::to_string);
            async move { adapter.save_custom_provider(provider, key).await }
        });
        reached.wait_for(|saves| *saves > 0).await.unwrap();
        (gate, saving)
    }

    /// Readers let every task in front of them take its turn.
    async fn settle() {
        for _ in 0..32 {
            tokio::task::yield_now().await;
        }
    }

    /// A save between its two writes has the new endpoint on disk beside the
    /// old key. A probe or an admission reading in that moment would send the
    /// old key to the new host — whatever the save rolls back later. Both
    /// wait for the save instead, and read the pair whole.
    #[tokio::test]
    async fn a_save_between_its_writes_is_never_read_half_applied() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = saved_gateway(dir.path()).await;
        assert_eq!(
            probed(&adapter).await,
            (
                "https://gw.example/v1".to_string(),
                Some("sk-old".to_string())
            ),
            "premise: the pair as it stands"
        );

        let (gate, saving) = parked_save(&adapter, "https://gw.example/v2", Some("sk-new")).await;
        assert_eq!(
            adapter.custom_provider("gw").unwrap().base_url,
            "https://gw.example/v2",
            "premise: the definition has landed"
        );
        assert_eq!(
            adapter.credentials.reveal_key("gw").await.as_deref(),
            Some("sk-old"),
            "premise: the key has not — the mixed pair is what a reader finds right now"
        );

        let mut probes = Vec::new();
        let mut admissions = Vec::new();
        for _ in 0..4 {
            probes.push(tokio::spawn({
                let adapter = adapter.clone();
                async move { probed(&adapter).await }
            }));
            admissions.push(tokio::spawn({
                let adapter = adapter.clone();
                async move { admitted(&adapter).await }
            }));
        }
        settle().await;
        assert!(
            probes.iter().all(|reader| !reader.is_finished()),
            "no probe reads the new endpoint beside the old key"
        );
        assert!(
            admissions.iter().all(|reader| !reader.is_finished()),
            "no admission reads a half-applied save"
        );

        gate.release();
        saving.await.unwrap().unwrap();
        for probe in probes {
            assert_eq!(
                probe.await.unwrap(),
                (
                    "https://gw.example/v2".to_string(),
                    Some("sk-new".to_string())
                ),
                "the probe reads the pair the save wrote"
            );
        }
        for admission in admissions {
            assert_eq!(
                admission.await.unwrap(),
                (
                    "https://gw.example/v1".to_string(),
                    Some("sk-new".to_string())
                ),
                "the record keeps its own endpoint, and takes the new key"
            );
        }
    }

    /// The other way round: a reader that holds the pair keeps a save — of
    /// the definition, of the key alone, of a removal — from its first write
    /// until the pair is read.
    #[tokio::test]
    async fn a_reader_in_front_of_a_write_holds_it_until_the_pair_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = saved_gateway(dir.path()).await;

        let held = adapter.pair.read().await;
        let writes = vec![
            tokio::spawn({
                let adapter = adapter.clone();
                async move {
                    adapter
                        .save_custom_provider(
                            gateway("https://gw.example/v2"),
                            Some("sk-new".into()),
                        )
                        .await
                }
            }),
            tokio::spawn({
                let adapter = adapter.clone();
                async move {
                    adapter
                        .save_key("gw", "sk-rotated")
                        .await
                        .map_err(|error| error.to_string())
                }
            }),
            tokio::spawn({
                let adapter = adapter.clone();
                async move {
                    adapter
                        .remove_key("gw")
                        .await
                        .map_err(|error| error.to_string())
                }
            }),
        ];
        settle().await;
        assert!(
            writes.iter().all(|write| !write.is_finished()),
            "no write starts over a reader that holds the pair"
        );
        assert_eq!(
            adapter.custom_provider("gw").unwrap().base_url,
            "https://gw.example/v1",
            "the definition has not moved"
        );
        assert_eq!(
            adapter.credentials.reveal_key("gw").await.as_deref(),
            Some("sk-old"),
            "the key has not moved"
        );

        drop(held);
        for write in writes {
            write.await.unwrap().unwrap();
        }
        assert_eq!(
            probed(&adapter).await,
            ("https://gw.example/v2".to_string(), None)
        );
    }

    /// A parked save whose key will not write: released, it takes the
    /// endpoint back, and the reader that waited sees the pair the save
    /// found — never the new endpoint, with either key.
    #[tokio::test]
    async fn a_rolled_back_save_leaves_its_readers_the_pair_it_found() {
        let dir = tempfile::tempdir().unwrap();
        let adapter = saved_gateway(dir.path()).await;
        jam_credential_store(dir.path());

        let (gate, saving) = parked_save(&adapter, "https://gw.example/v2", Some("sk-new")).await;
        let probe = tokio::spawn({
            let adapter = adapter.clone();
            async move { probed(&adapter).await }
        });
        settle().await;
        assert!(!probe.is_finished(), "the probe waits for the save");

        gate.release();
        let refused = saving.await.unwrap().unwrap_err();
        assert!(
            refused.contains("withdrawn"),
            "the failure says the endpoint went back: {refused}"
        );
        assert_eq!(
            probe.await.unwrap(),
            (
                "https://gw.example/v1".to_string(),
                Some("sk-old".to_string())
            )
        );
    }
}
