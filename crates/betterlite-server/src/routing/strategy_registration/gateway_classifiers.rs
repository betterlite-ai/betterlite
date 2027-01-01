use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use betterlite_config::sections::jev_classifier::Config as JevConfig;
use betterlite_router::complexity_scoring::classify::Scorer;
use betterlite_router::jev_classifier::logging::JevResponseObserver;
use betterlite_router::jev_classifier::service::{JevClassifierService, JevServiceDeps};
use betterlite_router::jev_classifier::settings::{Settings, SettingsInputs, Transport};
use betterlite_router::strategy_registration::complexity::gateway::{
    GatewayClassifiers, GatewayError, GatewayInputs, SolverClassifier,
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
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use secrecy::{ExposeSecret, SecretString};
use tokio::runtime::{Builder, Handle, RuntimeFlavor};
use tokio::task::unconstrained;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::app::inference::router_calls::classifier::SlotClassifierRouter;
use crate::app::inference::router_calls::jev_log::ProxyJevObserver;
use crate::app::pass_through::routes::deps::handler::Collaborators;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::routing::two_solver_classifier::router_config;
use crate::state::ServerState;

// the llm_v2 completion and _build_jev_client over this server's router; weak since the registration lives in its state
pub struct ServerClassifiers {
    pub state: Weak<ServerState>,
    pub secrets: SecretReader,
}

pub type SecretRead = Result<Option<SecretString>, SecretLookupError>;
pub type SecretLookupFn = Arc<dyn Fn(&'static str) -> BoxFuture<'static, SecretRead> + Send + Sync>;

// get_secret_str for the sync registration: the lookup runs on the server runtime while registration waits up to `wait`
pub struct SecretReader {
    pub lookup: SecretLookupFn,
    pub runtime: Handle,
    pub tasks: TaskTracker,
    pub wait: Duration,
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
                source: GatewayError::StateGone,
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
                source: GatewayError::StateGone,
            });
        };
        let settings = jev_settings(&self.secrets, &inputs)?;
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
    reader: &SecretReader,
    inputs: &GatewayInputs<'_>,
) -> Result<Settings, RegistrationError> {
    let gateway = |source| RegistrationError::Gateway {
        kind: ClassifierKind::Jev,
        source,
    };
    let classifier = inputs
        .declared
        .jev
        .as_ref()
        .ok_or_else(|| gateway(GatewayError::MissingJevConfig))?;
    let secrets = typesafe_secrets(reader, classifier).map_err(gateway)?;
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
    reader: &SecretReader,
    classifier: &JevConfig,
) -> Result<TypesafeSecrets, GatewayError> {
    let mut secrets = TypesafeSecrets {
        api_key: None,
        api_base: None,
    };
    let direct = classifier.deployment_name.is_none() && classifier.api_base.is_none();
    if direct && classifier.api_key.is_none() {
        secrets.api_key = reader.read("TYPESAFE_API_KEY")?;
    }
    if direct && (classifier.api_key.is_some() || secrets.api_key.is_some()) {
        secrets.api_base = reader.read("TYPESAFE_API_BASE")?;
    }
    Ok(secrets)
}

impl SecretReader {
    pub fn read(&self, name: &'static str) -> Result<Option<SecretString>, GatewayError> {
        let _context = self.runtime.enter();
        let mut lookup = (self.lookup)(name);
        // the environment answers at once, so only a lookup that yields goes on
        let inline = unconstrained(&mut lookup).now_or_never();
        let answer = match inline {
            Some(found) => found,
            // registration can hold a current_thread runtime's only thread, and that runtime can't drive the lookup then
            None if self.runtime.runtime_flavor() == RuntimeFlavor::CurrentThread => {
                self.read_on_own_runtime(name, lookup)?
            }
            None => self.read_on_runtime(name, lookup)?,
        };
        answer.map_err(|source| GatewayError::Secret { name, source })
    }

    fn read_on_runtime(
        &self,
        name: &'static str,
        lookup: BoxFuture<'static, SecretRead>,
    ) -> Result<SecretRead, GatewayError> {
        let (sender, receiver) = sync_channel(1);
        // the deadline starts here, not at the task's first poll
        let bounded = timeout(self.wait, lookup);
        let reading = self.tasks.spawn_on(
            async move {
                if let Ok(found) = bounded.await {
                    let _answered = sender.send(found);
                }
            },
            &self.runtime,
        );
        receiver.recv_timeout(self.wait).map_err(|source| {
            reading.abort();
            GatewayError::SecretWait { name, source }
        })
    }

    fn read_on_own_runtime(
        &self,
        name: &'static str,
        lookup: BoxFuture<'static, SecretRead>,
    ) -> Result<SecretRead, GatewayError> {
        let (sender, receiver) = sync_channel(1);
        let started = Instant::now();
        let wait = self.wait;
        let _reading = self.tasks.spawn_blocking_on(
            move || {
                let left = wait.saturating_sub(started.elapsed());
                match Builder::new_current_thread().enable_all().build() {
                    Ok(own) => {
                        // the deadline's timer has to belong to the runtime that drives it
                        let _inside = own.enter();
                        if let Ok(found) = own.block_on(timeout(left, lookup)) {
                            let _answered = sender.send(Ok(found));
                        }
                    }
                    Err(error) => {
                        let _answered = sender.send(Err(error));
                    }
                }
            },
            &self.runtime,
        );
        match receiver.recv_timeout(self.wait) {
            Ok(Ok(found)) => Ok(found),
            Ok(Err(source)) => Err(GatewayError::SecretRuntime { name, source }),
            Err(source) => Err(GatewayError::SecretWait { name, source }),
        }
    }
}

// get_secret_str over the live environment and the configured secret manager
pub fn live_lookup(secrets: LiveSecrets) -> SecretLookupFn {
    Arc::new(move |name: &'static str| {
        let reading = secrets.clone();
        async move { reading.secret_str(name).await }.boxed()
    })
}

// _log_response runs for the direct client only; a log that cannot be set up only warns, as LiteLLM's log failures do
fn observer(state: &Arc<ServerState>) -> Option<Arc<dyn JevResponseObserver>> {
    let built = shared_runtime(state).and_then(|runtime| {
        Ok(ProxyJevObserver {
            runtime,
            logs: Collaborators::new(state)?.logs,
            call_id: || Uuid::new_v4().to_string(),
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
