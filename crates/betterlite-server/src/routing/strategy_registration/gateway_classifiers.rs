use std::sync::{Arc, Weak};

use betterlite_config::sections::jev_classifier::Config as JevConfig;
use betterlite_router::complexity_scoring::classify::Scorer;
use betterlite_router::jev_classifier::logging::JevResponseObserver;
use betterlite_router::jev_classifier::service::{JevClassifierService, JevServiceDeps};
use betterlite_router::jev_classifier::settings::{Settings, SettingsInputs, Transport};
use betterlite_router::strategy_registration::complexity::gateway::{
    GatewayClassifiers, GatewayInputs, SolverClassifier,
};
use betterlite_router::strategy_registration::error::RegistrationError;
use betterlite_router::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use betterlite_router::two_solver_classifier::config::Config;
use betterlite_router::two_solver_classifier::error::TwoSolverError;
use betterlite_router::two_solver_classifier::service::TwoSolverService;
use betterlite_router::two_solver_classifier::settings::SolverSettings;
use betterlite_router::two_solver_classifier::validation::{RouterInputs, validate_router};
use betterlite_router_ports::classifier_ports::RouterClassifier;
use betterlite_router_ports::classifier_ports::jev::JevClient;
use futures_util::FutureExt as _;
use secrecy::{ExposeSecret, SecretString};
use tokio::task::unconstrained;

use crate::app::inference::router_calls::classifier::SlotClassifierRouter;
use crate::app::inference::router_calls::jev_log::ProxyJevObserver;
use crate::app::pass_through::routes::deps::handler::Collaborators;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::routing::two_solver_classifier::router_config;
use crate::state::ServerState;

const STATE_GONE: &str = "the server state is gone";
const MISSING_JEV_CONFIG: &str = "jev_classifier_config is required when classifier_type is 'jev'";

// the llm_v2 completion and _build_jev_client over this server's router; weak since the registration lives in its state
pub struct ServerClassifiers {
    pub state: Weak<ServerState>,
}

struct TypesafeSecrets {
    api_key: Option<SecretString>,
    api_base: Option<SecretString>,
}

impl GatewayClassifiers for ServerClassifiers {
    fn llm_v2(&self, inputs: GatewayInputs<'_>) -> Result<SolverClassifier, RegistrationError> {
        let Some(state) = self.state.upgrade() else {
            return Err(RegistrationError::Gateway {
                kind: ClassifierKind::LlmV2,
                message: STATE_GONE.to_owned(),
            });
        };
        let privacy = &state.config.sections.logging_privacy;
        let settings = SolverSettings::resolve(
            &inputs.llm,
            &solver_config(&inputs)?,
            privacy.turn_off_message_logging,
        )?;
        let completion = Arc::new(RouterClassifier {
            router: Arc::new(SlotClassifierRouter {
                state: Arc::downgrade(&state),
            }),
        });
        Ok(SolverClassifier {
            model: settings.model.clone(),
            vision: settings.vision,
            service: TwoSolverService::new(settings, completion, inputs.clock),
        })
    }

    fn jev(&self, inputs: GatewayInputs<'_>) -> Result<JevClassifierService, RegistrationError> {
        let Some(state) = self.state.upgrade() else {
            return Err(RegistrationError::Gateway {
                kind: ClassifierKind::Jev,
                message: STATE_GONE.to_owned(),
            });
        };
        let settings = jev_settings(&state, &inputs)?;
        let router = Arc::new(SlotClassifierRouter {
            state: Arc::downgrade(&state),
        });
        let client =
            JevClient::for_transport(&settings.transport, router, state.shared.client.clone());
        let observer = match &settings.transport {
            Transport::Http { .. } => observer(&state),
            Transport::Deployment { .. } => None,
        };
        let deps = JevServiceDeps {
            transport: Arc::new(client),
            scorer: Scorer::new(inputs.scoring)?,
            catalog: Arc::clone(&state.shared.model_cost),
            observer,
            clock: inputs.clock,
        };
        Ok(JevClassifierService::new(settings, deps))
    }
}

// ComplexityRouterConfig._validate_llm_v2 over the router's resolved tiers, prompts and fallback
fn solver_config(inputs: &GatewayInputs<'_>) -> Result<Config, RegistrationError> {
    let declared = inputs.declared;
    let section = declared
        .two_solver
        .as_ref()
        .ok_or(TwoSolverError::ConfigRequired)?;
    // the nested LLMV2Config validates its profiles before the router config validator runs
    let config = router_config(section)?;
    let llm = declared.classifier.classifier_llm_config.as_ref();
    validate_router(
        Some(&config),
        &RouterInputs {
            classifier_type: ClassifierKind::LlmV2,
            classifier_fallback: ClassifierFallback::from(declared.classifier.classifier_fallback),
            adaptive: declared.adaptive.adaptive,
            classification_prompt: inputs.llm.classification_prompt,
            classification_examples: inputs.llm.classification_examples,
            classifier_prompt_override: llm.is_some_and(|judge| {
                judge.system_prompt.is_some() || judge.classification_rubric.is_some()
            }),
            tiers: &inputs.resolved.tiers,
        },
    )?;
    Ok(config)
}

// ComplexityRouter.__init__ builds the client only for a jev router with its config, and a Settings error fails it
fn jev_settings(
    state: &ServerState,
    inputs: &GatewayInputs<'_>,
) -> Result<Settings, RegistrationError> {
    let Some(classifier) = inputs.declared.jev.as_ref() else {
        return Err(RegistrationError::Gateway {
            kind: ClassifierKind::Jev,
            message: MISSING_JEV_CONFIG.to_owned(),
        });
    };
    let secrets = typesafe_secrets(state, classifier)?;
    let settings = Settings::resolve(&SettingsInputs {
        classifier,
        tiers: &inputs.resolved.tiers,
        classifier_fallback: ClassifierFallback::from(
            inputs.declared.classifier.classifier_fallback,
        ),
        context: inputs.llm.context,
        typesafe_api_key: secrets.api_key.as_ref(),
        typesafe_api_base: secrets.api_base.as_ref().map(ExposeSecret::expose_secret),
    })?;
    Ok(settings)
}

// get_secret_str for the TYPESAFE_ names the config leaves out, the base only once a key is known
fn typesafe_secrets(
    state: &ServerState,
    classifier: &JevConfig,
) -> Result<TypesafeSecrets, RegistrationError> {
    let mut secrets = TypesafeSecrets {
        api_key: None,
        api_base: None,
    };
    let direct = classifier.deployment_name.is_none() && classifier.api_base.is_none();
    if direct && classifier.api_key.is_none() {
        secrets.api_key = typesafe_secret(state, "TYPESAFE_API_KEY")?;
    }
    if direct && (classifier.api_key.is_some() || secrets.api_key.is_some()) {
        secrets.api_base = typesafe_secret(state, "TYPESAFE_API_BASE")?;
    }
    Ok(secrets)
}

// registration is sync, so a lookup that has to wait is refused, and unconstrained keeps a spent task budget out of it
fn typesafe_secret(
    state: &ServerState,
    name: &str,
) -> Result<Option<SecretString>, RegistrationError> {
    let lookup = unconstrained(state.shared.live_secrets.secret_str(name));
    let message = match lookup.now_or_never() {
        Some(Ok(secret)) => return Ok(secret),
        Some(Err(error)) => format!("{name} could not be read: {error}"),
        None => format!("{name} could not be read without waiting on the secret manager"),
    };
    Err(RegistrationError::Gateway {
        kind: ClassifierKind::Jev,
        message,
    })
}

// _log_response runs for the direct client only; a log that cannot be set up only warns, as LiteLLM's log failures do
fn observer(state: &Arc<ServerState>) -> Option<Arc<dyn JevResponseObserver>> {
    let built = shared_runtime(state).and_then(|runtime| {
        Ok(ProxyJevObserver {
            runtime,
            logs: Collaborators::new(state)?.logs,
        })
    });
    match built {
        Ok(observer) => {
            let shared: Arc<dyn JevResponseObserver> = Arc::new(observer);
            Some(shared)
        }
        Err(error) => {
            tracing::warn!("JEV response logging is off: {error}");
            None
        }
    }
}
