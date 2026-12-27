use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::api::vector_store_search::Settings;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::openai_credentials::Settings as Credentials;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::vector_retrieval_context::search::{Direct, OpenAi, Search};
use betterlite_core::api::vector_retrieval_context::{Hook, HookError, Log, Options, Prompt};
use betterlite_core::api::vector_search_execution::openai::OpenAiSearchConfig;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_core::api::vector_store_search::error::VectorStoreSearchError;
use betterlite_core::api::vector_store_search::service::SearchCall;
use betterlite_core::api::vector_tool_selection::database::PrismaVectorStoreSelection;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_ops::vector_retrieval_guardrails::{ScanError, Scanner};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

use self::fixtures::{Mode, Script};
use self::projection::project;
use super::call_kind::CallKind;
use super::error::SdkHttpError;
use super::result::Failure;
use super::result::kinds::SdkResult;
use betterlite_core::api::vector_stores::SEARCH_FAILURES;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchFailure;

mod fixtures;
mod projection;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    runs: Vec<Run>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    prompt: Prompt,
    #[serde(default)]
    options: Options,
    stores: Option<Vec<LiteLlmManagedVectorStore>>,
    litellm_params: Option<Json>,
    mode: Option<Json>,
    #[serde(default)]
    router: bool,
    #[serde(default)]
    guardrails: Mode,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Outcome {
    runs: Vec<Observation>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Observation {
    prompt: Option<Prompt>,
    tools: Option<Vec<JsonObject>>,
    log: Log,
    routed_metadata: Vec<Json>,
    scans: Vec<(String, String)>,
    failure: Option<Failure>,
}

impl Run {
    fn initial_log(&self) -> Log {
        let mut log = Log::default();
        if let Some(value) = &self.litellm_params {
            log.model_call_details
                .insert("litellm_params".to_owned(), value.clone());
        }
        log
    }
}

struct Router<'call> {
    direct: &'call mut dyn Search,
    seen: Vec<Json>,
}

#[async_trait]
impl Search for Router<'_> {
    async fn search(
        &mut self,
        registry: &VectorStoreRegistry,
        call: SearchCall<'_>,
    ) -> Result<Json, VectorStoreSearchError> {
        if let Some(value) = call.kwargs.get("metadata") {
            self.seen.push(value.clone());
        }
        self.direct.search(registry, call).await
    }
}

struct Runtime {
    ports: OpenAi,
    settings: Settings,
    redactor: Redactor,
}

impl CallKind for Call {
    async fn send(
        &self,
        api_base: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<SdkResult, SdkHttpError> {
        let policy =
            ProxyPolicy::resolve(&ProxyTrust::default(), env).map_err(SdkHttpError::ProxyPolicy)?;
        let client = ProxiedClient::outbound(&Arc::new(policy))
            .map_err(|error| SdkHttpError::Client(Box::new(error)))?;
        let config = OpenAiSearchConfig::new(
            Credentials::default(),
            LiteLlmGlobals::default(),
            Some(SecretString::from("sk-vector")),
            Some(api_base.to_owned()),
        );
        let runtime = Runtime {
            ports: OpenAi {
                client,
                config: Arc::new(config),
            },
            settings: Settings::load(env)
                .map_err(|error| SdkHttpError::Invalid(error.to_string()))?,
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(SdkHttpError::Redactor)?,
        };
        let mut runs = Vec::new();
        for run in &self.runs {
            runs.push(runtime.observe(run, api_base).await?);
        }
        Ok(SdkResult::VectorRetrievalContext {
            value: Box::new(Outcome { runs }),
        })
    }
}

impl Runtime {
    fn state(&self) -> Result<LoggingState, SdkHttpError> {
        let init = serde_json::from_str(
            r#"{"model":"vector-store","call_type":"vector_store_search","start_time":"2026-01-01T00:00:00Z","litellm_call_id":"search","function_id":"retrieve"}"#
        ).map_err(SdkHttpError::Serialize)?;
        let mut context = CorrelationContext::default();
        let correlation = CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        };
        LoggingState::new(
            init,
            correlation,
            &self.redactor,
            String::new,
            Duration::default,
        )
        .map_err(SdkHttpError::LoggingState)
    }

    fn environment(&self, state: &LoggingState) -> PrePostEnv<'_> {
        PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.redactor,
            log: &TracingSink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: state.start_time,
        }
    }

    async fn observe(&self, run: &Run, api_base: &str) -> Result<Observation, SdkHttpError> {
        let mut state = self.state()?;
        let mut other = self.state()?;
        let env = self.environment(&state);
        let bind = |logging| Direct {
            ports: &self.ports,
            settings: self.settings,
            log: LogContext {
                state: logging,
                env: &env,
            },
        };
        let mut direct = bind(&mut state);
        let mut backend = bind(&mut other);
        let mut router = Router {
            direct: &mut backend,
            seen: Vec::new(),
        };
        let mut registry = registry_for(run.stores.as_deref(), api_base)?;
        let script = Script::new(run.guardrails)?;
        let mut scanner = Scanner(&script);
        let mut hook = Hook {
            registry: registry.as_mut(),
            database: None::<&PrismaVectorStoreSelection<'_>>,
            direct: &mut direct,
            router: run.router.then_some(&mut router),
            guardrails: &mut scanner,
            failure_mode: run.mode.as_ref(),
            redactor: &self.redactor,
        };
        let mut options = run.options.clone();
        let mut log = run.initial_log();
        let answer = hook
            .prompt(run.prompt.clone(), &mut options, &mut log)
            .await;
        observation(answer, log, options.tools, router.seen, &script)
    }
}

fn registry_for(
    stores: Option<&[LiteLlmManagedVectorStore]>,
    base: &str,
) -> Result<Option<VectorStoreRegistry>, SdkHttpError> {
    let Some(configured) = stores else {
        return Ok(None);
    };
    let mut registry = VectorStoreRegistry::default();
    for store in configured {
        let mut record = store.clone();
        let mut kwargs = record
            .litellm_params
            .take()
            .map(serde_json::from_value::<JsonObject>)
            .transpose()
            .map_err(SdkHttpError::Serialize)?
            .unwrap_or_default();
        kwargs.insert("api_base".to_owned(), Json::Text(base.to_owned()));
        record.litellm_params =
            Some(serde_json::to_value(kwargs).map_err(SdkHttpError::Serialize)?);
        registry.stores.push(record);
    }
    Ok(Some(registry))
}

fn observation(
    answer: Result<Prompt, HookError<ScanError>>,
    mut log: Log,
    tools: Option<Vec<JsonObject>>,
    routed_metadata: Vec<Json>,
    script: &Script,
) -> Result<Observation, SdkHttpError> {
    for diagnostic in &mut log.diagnostics {
        if diagnostic.starts_with("Error in VectorStorePreCallHook") {
            diagnostic.truncate("Error in VectorStorePreCallHook".len());
        }
    }
    let (prompt, mut failure) = match answer {
        Ok(returned) => (Some(returned), None),
        Err(error) => (None, Some(project(error)?)),
    };
    if let Some(value) = log.model_call_details.get(SEARCH_FAILURES) {
        let failures: Vec<VectorStoreSearchFailure> = serde_json::to_value(value)
            .and_then(serde_json::from_value)
            .map_err(SdkHttpError::Serialize)?;
        for item in failures {
            for line in &mut log.diagnostics {
                *line = line.replace(&item.error, "<sdk>");
            }
            if let Some(error) = &mut failure {
                error.message = error.message.replace(&item.error, "<sdk>");
            }
        }
    }
    Ok(Observation {
        prompt,
        failure,
        log,
        tools,
        routed_metadata,
        scans: script.scans(),
    })
}
