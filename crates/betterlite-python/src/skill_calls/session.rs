use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_anthropic::skills::wire::{DeleteSkillResponse, ListSkillsResponse, Skill};
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_config::loader::startup::process_environment;
use betterlite_context::core_settings::CoreSettings;
use betterlite_core::api::skills::get_delete::call::{
    LITELLM_PROXY_PROVIDER, SkillCall, SkillRequest, SkillsCallParams,
};
use betterlite_core::api::skills::get_delete::error::{
    SkillAction, SkillsCallError, SkillsFailureError, failure as skill_failure,
};
use betterlite_core::api::skills::get_delete::hosted::HostedSkillsHandlers;
use betterlite_core::api::skills::get_delete::service::SkillsService;
use betterlite_core::api::skills::transport::HttpSkills;
use betterlite_core::messages_host_binding::live::{AnthropicReads, anthropic_settings};
use betterlite_error::dispatch::{DispatchInput, RawException, dispatch};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::completion::setup::outbound_client;
use crate::skill_calls::convert;
use crate::skill_calls::error::{SessionError, SkillFailure, no_database_failure};
use crate::skill_calls::hosted::NoDatabaseSkills;

mod create;
mod list;

// The one answer a skill operation produces; untagged, so Python sees the provider's own JSON object.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(super) enum SkillOutcome {
    Skill(Skill),
    Deleted(DeleteSkillResponse),
    Listed(ListSkillsResponse),
}

pub(super) type Answer = Result<SkillOutcome, SkillFailure>;
// One call's parsed arguments and the file bytes their $file markers name.
pub(super) type Call = (IndexMap<String, Json>, Vec<Vec<u8>>);

// The operation one Python call asks for, named after the session method that took it.
#[derive(Clone, Copy)]
pub(super) enum Mode {
    Create,
    List,
    Get,
    Delete,
}

// The process settings a skill session reads: no file config, so the process environment is the whole input.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SessionWire {
    environment: Option<BTreeMap<String, String>>,
}

// The pre-call update every service runs needs a logging state; the Python package registers no callbacks.
pub(super) fn call_logging(
    redactor: &Redactor,
    call_type: &str,
    kwargs: &IndexMap<String, Json>,
    litellm_call_id: Option<&str>,
) -> Result<LoggingState, LoggingStateError> {
    let init = LoggingInit {
        model: String::new(),
        call_type: call_type.to_owned(),
        start_time: Utc::now().fixed_offset(),
        litellm_call_id: litellm_call_id.map_or_else(|| Uuid::new_v4().to_string(), str::to_owned),
        function_id: String::new(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
        kwargs: kwargs.clone(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut context = CorrelationContext::default();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        redactor,
        || Uuid::new_v4().to_string(),
        Duration::default,
    )
}

// The names get_auth_header and get_api_base read, which a failed read names without any value.
const ANTHROPIC_NAMES: &str =
    "ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN, ANTHROPIC_API_BASE and ANTHROPIC_BASE_URL";

// LiteLLM's get_secret raises out of validate_environment, and exception_type maps it like any other ValueError.
fn lookup_failure(error: &SecretLookupError, provider: &str, redactor: &Redactor) -> SkillFailure {
    let message = format!("{ANTHROPIC_NAMES} could not be read: {error}");
    let raw = RawException {
        model: String::new(),
        custom_llm_provider: provider.to_owned(),
        error_str: message.clone(),
        status_code: None,
        status_code_is_synthesized: false,
        message: Some(message),
        body: None,
        exception_type: "ValueError".to_owned(),
    };
    SkillFailure {
        class: dispatch(&DispatchInput::Raw(Box::new(raw)), redactor),
    }
}

// Everything one Python native session owns: the clients, the session's secret reader and the services' clock settings.
pub(super) struct SkillCore {
    http: HttpSkills,
    client: ProxiedClient,
    hosted: HostedSkillsHandlers<NoDatabaseSkills>,
    secrets: LiveSecrets,
    core: CoreSettings,
    redactor: Redactor,
}

impl SkillCore {
    pub(super) fn build(settings: &str, lookup: SecretLookup) -> Result<Self, SessionError> {
        let wire: SessionWire = serde_json::from_str(settings)?;
        let environment = wire.environment.unwrap_or_else(process_environment);
        let client = outbound_client(&environment)?;
        let timeout = RequestTimeout::resolve(&environment)?;
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?;
        Ok(Self {
            http: HttpSkills::new(client.clone()),
            client,
            hosted: HostedSkillsHandlers {
                create: Box::new(|| Arc::new(NoDatabaseSkills)),
                cached: Mutex::new(None),
            },
            secrets: LiveSecrets {
                lookup: Arc::new(lookup),
                environment: Arc::new(AsyncMutex::new(environment)),
            },
            core: CoreSettings {
                request_timeout_seconds: timeout.seconds,
                request_timeout_explicit: timeout.explicitly_set,
                litellm_request_timeout: None,
                model_timeout_overrides: Vec::new(),
            },
            redactor,
        })
    }

    pub(super) async fn skill(&self, action: SkillAction, args: IndexMap<String, Json>) -> Answer {
        let arguments = convert::skill::arguments(args)?;
        let mut call = SkillCall {
            skill_id: &arguments.skill_id,
            params: arguments.params,
            kwargs: &arguments.kwargs,
            litellm_call_id: arguments.litellm_call_id.as_deref(),
        };
        let call_type = match action {
            SkillAction::Get => "get_skill",
            SkillAction::Delete => "delete_skill",
        };
        let mut logging = self.prepare(call_type, &call, &arguments.kwargs)?;
        let anthropic = self.anthropic(&mut call.params).await?;
        let service = SkillsService {
            http: &self.http,
            hosted: &self.hosted,
            anthropic: &anthropic,
            core: &self.core,
            redactor: &self.redactor,
        };
        let request = SkillRequest {
            call: &call,
            logging: &mut logging,
        };
        let answer: Result<SkillOutcome, SkillsFailureError> = match action {
            SkillAction::Get => service.get_skill(request).await.map(SkillOutcome::Skill),
            SkillAction::Delete => service
                .delete_skill(request)
                .await
                .map(SkillOutcome::Deleted),
        };
        answer.map_err(|failure| SkillFailure {
            class: failure.class,
        })
    }

    pub(super) async fn execute(&self, mode: Mode, call: Call) -> Answer {
        let (args, blobs) = call;
        match mode {
            Mode::Create => create::skill(self, args, blobs).await,
            Mode::List => list::skill(self, args).await,
            Mode::Get => self.skill(SkillAction::Get, args).await,
            Mode::Delete => self.skill(SkillAction::Delete, args).await,
        }
    }

    // validate_environment's get_auth_header and get_api_base: a name is read only where the call's own value is unset
    async fn anthropic(
        &self,
        params: &mut SkillsCallParams,
    ) -> Result<AnthropicSettings, SkillFailure> {
        // get_api_key is `api_key or get_secret_str(...)`, so an empty key reads the name as a missing one does
        if params
            .api_key
            .as_ref()
            .is_some_and(|key| key.expose_secret().is_empty())
        {
            params.api_key = None;
        }
        let provider = params.provider();
        // ProviderConfigManager has a skills config for Anthropic only, and no other provider reads these names
        let anthropic = provider == "anthropic";
        let reads = AnthropicReads {
            key: anthropic && params.api_key.is_none(),
            base: anthropic && params.api_base.as_deref().is_none_or(str::is_empty),
        };
        anthropic_settings(&self.secrets, reads)
            .await
            .map_err(|error| lookup_failure(&error, provider, &self.redactor))
    }

    // Both skill actions share the hosted check and the pre-call logging the services write into.
    fn prepare(
        &self,
        call_type: &'static str,
        call: &SkillCall<'_>,
        kwargs: &IndexMap<String, Json>,
    ) -> Result<LoggingState, SkillFailure> {
        if call.params.provider() == LITELLM_PROXY_PROVIDER {
            return Err(no_database_failure(&self.redactor));
        }
        call_logging(&self.redactor, call_type, kwargs, call.litellm_call_id).map_err(|error| {
            SkillFailure {
                class: skill_failure(SkillsCallError::from(error), call, &self.redactor).class,
            }
        })
    }
}
