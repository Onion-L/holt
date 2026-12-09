//! Turn execution resolution and dispatch (tech-design §3.5): the seam
//! where a frozen [`ExecutionTarget`] becomes a runnable plan, before any
//! queue checkpoint is written.
//!
//! Two executors share this seam — the Holt Agent loop and the external
//! (Antigravity) executor. Resolution is all-or-nothing: a disabled
//! instance, an incompatible runtime, or a vanished model is an
//! *admission failure* with a repair path, never a silent substitution
//! of another account, agent, model, or API key (REQ-07).

use holt_core::ai::types::Model as CoreModel;
use holt_proto::{AgentRef, ExecutionTarget, ReasoningLevel};

use crate::EngineService;
use crate::agent::TurnEnd;
use crate::antigravity::runtime::RuntimeLease;
use crate::providers::ProviderAdapter;

/// Why a target could not be admitted. `BadParams` mirrors the wire
/// validation the RPC layer already surfaces for a malformed
/// provider/model pair; `Unavailable` is the actionable repair-path
/// failure (configure the provider, sign in to the instance, pick a
/// model the account still offers).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionError {
    BadParams(String),
    Unavailable(String),
}

impl std::fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdmissionError::BadParams(m) | AdmissionError::Unavailable(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for AdmissionError {}

/// The resolved Antigravity-side plan: which instance and model the
/// external executor must use verbatim. Filled in by the instance /
/// runtime / catalog resolution (tasks 04/06/10) and consumed by the
/// external executor (task 12).
#[derive(Debug, Clone)]
pub struct ResolvedAntigravity {
    pub instance_id: String,
    pub model: String,
    pub reasoning: Option<ReasoningLevel>,
    /// The pinned runtime this Turn's session runs on. Held for the
    /// whole Turn so an update cannot swap the binary mid-flight.
    pub lease: RuntimeLease,
}

/// A target after admission resolution — the value an `AgentRun` carries
/// for its whole life, so a later picker change can never rewrite a
/// running or queued Turn (REQ-04).
#[derive(Debug, Clone)]
#[allow(dead_code)] // the Antigravity variant is constructed once tasks 04–12 land
pub enum ResolvedExecution {
    Holt {
        /// The core model handle the Holt loop runs (boxed: the handle
        /// dwarfs the external variant, and runs clone resolutions).
        model: Box<CoreModel>,
        /// The provider key paired with the model (one version of the
        /// pair, so a save in flight is never admitted half-applied).
        api_key: String,
    },
    Antigravity(ResolvedAntigravity),
}

#[allow(dead_code)] // consumed by the external executor (task 12) and handoff (task 15)
impl ResolvedExecution {
    pub fn is_holt(&self) -> bool {
        matches!(self, ResolvedExecution::Holt { .. })
    }

    /// The agent identity this resolution runs under — the handoff
    /// comparison key (model changes do not move it, REQ-05).
    pub fn agent_ref(&self) -> AgentRef {
        match self {
            ResolvedExecution::Holt { .. } => AgentRef::Holt,
            ResolvedExecution::Antigravity(resolved) => AgentRef::Antigravity {
                instance_id: resolved.instance_id.clone(),
            },
        }
    }

    /// Whether switching from `self` to `next` crosses an agent/instance
    /// boundary and therefore needs a handoff (task 15).
    pub fn needs_handoff(&self, next: &ResolvedExecution) -> bool {
        !self.agent_ref().same_execution(&next.agent_ref())
    }
}

/// Resolves a frozen target against the provider catalog (Holt path) —
/// the one place the endpoint/key pair enters a run. External targets
/// resolve through the instance store instead; until that lands
/// (tasks 04–12) they fail admission here with the repair path named,
/// which is the correct REQ-07 behavior for an unconfigured instance.
pub async fn resolve(
    providers: &ProviderAdapter,
    target: &ExecutionTarget,
) -> Result<ResolvedExecution, AdmissionError> {
    target.validate().map_err(AdmissionError::BadParams)?;
    match &target.agent {
        AgentRef::Holt => {
            let provider = target
                .provider
                .as_ref()
                .expect("validate() guarantees a Holt provider");
            let (model, api_key) = providers
                .model_with_key(provider.as_str(), &target.model)
                .await;
            // Key first, as admission always did: an unconfigured
            // provider's models may not even resolve, and "not
            // configured" is the actionable answer either way.
            let api_key = api_key.ok_or_else(|| {
                AdmissionError::Unavailable(format!("provider {provider} is not configured"))
            })?;
            let model = model.map_err(AdmissionError::BadParams)?;
            Ok(ResolvedExecution::Holt {
                model: Box::new(model),
                api_key,
            })
        }
        AgentRef::Antigravity { instance_id } => Err(AdmissionError::Unavailable(format!(
            "Antigravity instance {instance_id} needs full service resolution (sign-in/runtime checks)"
        ))),
    }
}

/// Resolves a target against the full service (instances, runtime,
/// catalog, credentials) — the admission path `start_turn` uses. The
/// external leg validates the instance, its cached catalog, and a
/// selectable runtime, then pins the lease for the Turn.
pub async fn resolve_with_service(
    service: &EngineService,
    target: &ExecutionTarget,
) -> Result<ResolvedExecution, AdmissionError> {
    target.validate().map_err(AdmissionError::BadParams)?;
    match &target.agent {
        AgentRef::Holt => resolve(&service.providers, target).await,
        AgentRef::Antigravity { instance_id } => {
            resolve_antigravity_with_service(service, instance_id, target).await
        }
    }
}

async fn resolve_antigravity_with_service(
    service: &EngineService,
    instance_id: &str,
    target: &ExecutionTarget,
) -> Result<ResolvedExecution, AdmissionError> {
    let record = {
        let store = service
            .agent_instances
            .read()
            .unwrap_or_else(|e| e.into_inner());
        store
            .validate_for_execution(instance_id)
            .map_err(AdmissionError::Unavailable)?
            .clone()
    };
    crate::antigravity::catalog::validate_model(&record, &target.model)
        .map_err(AdmissionError::Unavailable)?;
    let stored_key =
        crate::agents::reveal_api_key(&service.providers.credentials, instance_id).await;
    let env = crate::antigravity::profile::child_env(
        &service.data_dir,
        &record,
        stored_key.as_deref(),
        &std::env::vars().collect(),
    );
    crate::agents::ensure_profile_dir(&service.data_dir, instance_id)
        .map_err(|e| AdmissionError::Unavailable(e.to_string()))?;
    let lease = service
        .antigravity_runtime
        .select(&record, env)
        .await
        .map_err(|e| AdmissionError::Unavailable(e.to_string()))?;
    Ok(ResolvedExecution::Antigravity(ResolvedAntigravity {
        instance_id: instance_id.to_string(),
        model: target.model.clone(),
        reasoning: target.reasoning,
        lease,
    }))
}

/// Runs a prepared Turn through its resolved executor. The queue driver
/// calls this one function; the Holt loop consumes the run exactly as
/// before, and external runs execute against their native session.
pub(crate) async fn dispatch(service: &EngineService, run: crate::agent::AgentRun) -> TurnEnd {
    match &run.resolved {
        ResolvedExecution::Holt { .. } => crate::agent::run_agent_command(run).await,
        ResolvedExecution::Antigravity(_) => {
            crate::antigravity::execute::run_external_turn(service, run).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use holt_proto::ProviderId;

    fn antigravity(instance: &str, model: &str) -> ExecutionTarget {
        ExecutionTarget::antigravity(instance.into(), model.into(), None)
    }

    #[test]
    fn handoff_boundary_follows_agent_and_instance_not_model() {
        let holt = ResolvedExecution::Antigravity(ResolvedAntigravity {
            instance_id: "a".into(),
            model: "m1".into(),
            reasoning: None,
            lease: crate::antigravity::runtime::RuntimeLease::for_test("/bin/agy".into()),
        });
        let same_instance_other_model = ResolvedExecution::Antigravity(ResolvedAntigravity {
            instance_id: "a".into(),
            model: "m2".into(),
            reasoning: Some(ReasoningLevel::High),
            lease: crate::antigravity::runtime::RuntimeLease::for_test("/bin/agy".into()),
        });
        let other_instance = ResolvedExecution::Antigravity(ResolvedAntigravity {
            instance_id: "b".into(),
            model: "m1".into(),
            reasoning: None,
            lease: crate::antigravity::runtime::RuntimeLease::for_test("/bin/agy".into()),
        });
        assert!(!holt.needs_handoff(&same_instance_other_model));
        assert!(holt.needs_handoff(&other_instance));
        assert_eq!(holt.agent_ref().instance_id(), Some("a"));
    }

    #[test]
    fn invalid_targets_fail_validation_before_resolution() {
        // Holt without provider / external with provider never reach the
        // catalog: validate() is the first gate in resolve(), and its
        // errors surface as BadParams, matching the old provider/model
        // admission wording paths.
        let bad_holt = ExecutionTarget {
            agent: AgentRef::Holt,
            provider: None,
            model: "m".into(),
            reasoning: None,
            model_options: Default::default(),
        };
        assert!(matches!(
            bad_holt.validate(),
            Err(m) if m.contains("requires a provider")
        ));
        let bad_ext = ExecutionTarget {
            agent: AgentRef::Antigravity {
                instance_id: "i".into(),
            },
            provider: Some(ProviderId("openai".into())),
            model: "m".into(),
            reasoning: None,
            model_options: Default::default(),
        };
        assert!(bad_ext.validate().is_err());
        assert!(antigravity("i", "m").validate().is_ok());
        assert!(antigravity("", "m").validate().is_err());
    }
}
