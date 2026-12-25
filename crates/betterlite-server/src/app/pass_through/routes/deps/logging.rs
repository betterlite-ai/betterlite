use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use betterlite_logging::dynamic_callbacks::params::standard_callback_params;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_logging::logging_privacy::callbacks::TrustedCallbacks;
use betterlite_logging::logging_privacy::request::PrivacyRequest;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, Messages, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, SuccessHandlerDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use secrecy::SecretString;
use uuid::Uuid;

use crate::pass_through_lifecycle::request_prep::errors::{LoggingFailure, PassThroughError};
use crate::pass_through_lifecycle::request_prep::logging::{
    LoggingObjectFactory, LoggingObjectSpec, PassThroughLoggingObject,
};
use crate::passthrough::callbacks::TRUSTED_CALLBACK_VARS_FIELD;

// LiteLLM's Logging(...) for one pass-through call, whose success runs the server's one success handler
pub struct PassThroughLogs {
    pub success: Arc<OwnedSuccessHandler>,
    pub redactor: Arc<Redactor>,
}

// What Logging.__init__ reads off the team's kwargs: the standard callback params and the proxy-stamped trusted copy
struct TeamVars {
    params: IndexMap<String, Json>,
    trusted: IndexMap<String, SecretString>,
}

impl LoggingObjectFactory for PassThroughLogs {
    fn create(
        &self,
        spec: &LoggingObjectSpec<'_>,
    ) -> Result<Arc<PassThroughLoggingObject>, PassThroughError> {
        let init = logging_init(spec)?;
        let mut correlation = CorrelationContext::default();
        let setup = CorrelationSetup {
            context: &mut correlation,
            settings: CorrelationSettings::default(),
        };
        let started = Instant::now();
        let logging = LoggingState::new(
            init,
            setup,
            &self.redactor,
            || Uuid::new_v4().to_string(),
            || started.elapsed(),
        )
        .map_err(|source| PassThroughError::Logging {
            source: LoggingFailure::State { source },
        })?;
        let object = StreamLoggingObject {
            slot: Mutex::new(Some(StreamLoggingState {
                logging,
                correlation,
            })),
            dispatch: Arc::new(SuccessHandlerDispatch {
                callbacks: Arc::clone(&self.success),
            }),
        };
        Ok(Arc::new(PassThroughLoggingObject {
            object: Arc::new(object),
            passthrough_guardrails_config: Mutex::new(None),
        }))
    }
}

// The body goes in as one user message, and the team's callbacks as the dynamic success and failure lists
fn logging_init(spec: &LoggingObjectSpec<'_>) -> Result<LoggingInit, PassThroughError> {
    let team = spec.team_callbacks;
    let kwargs = team.logging_kwargs.clone().unwrap_or_default();
    let vars = team_vars(&kwargs)?;
    let mut message = IndexMap::new();
    message.insert("role".to_owned(), Json::Text("user".to_owned()));
    message.insert("content".to_owned(), Json::Text(spec.message.to_owned()));
    Ok(LoggingInit {
        model: spec.model.to_owned(),
        call_type: spec.call_type.to_owned(),
        start_time: spec.start_time,
        litellm_call_id: spec.call_id.to_owned(),
        function_id: spec.function_id.to_owned(),
        messages: Some(Messages::Values(vec![Json::Object(message)])),
        stream: Some(spec.stream),
        litellm_trace_id: None,
        kwargs,
        litellm_params: IndexMap::new(),
        callback_dynamic_params: vars.params,
        trusted_callback_vars: vars.trusted.into_iter().collect(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks {
            input: None,
            success: team.success_callbacks.clone(),
            async_success: None,
            failure: team.failure_callbacks.clone(),
            async_failure: None,
        },
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    })
}

// The privacy read must not see the trusted copy as smuggled metadata, so it reads the kwargs without it
fn team_vars(kwargs: &IndexMap<String, Json>) -> Result<TeamVars, PassThroughError> {
    let mut direct = kwargs.clone();
    let mut trusted = IndexMap::new();
    // resolve_team_callback_wiring stamps only text values into the trusted copy
    if let Some(Json::Object(values)) = direct.shift_remove(TRUSTED_CALLBACK_VARS_FIELD) {
        for (name, value) in values {
            if let Json::Text(text) = value {
                trusted.insert(name, SecretString::from(text));
            }
        }
    }
    let encoded = serde_json::to_vec(&direct).map_err(|source| PassThroughError::Logging {
        source: LoggingFailure::Encode { source },
    })?;
    let request: PrivacyRequest =
        serde_json::from_slice(&encoded).map_err(|source| PassThroughError::Logging {
            source: LoggingFailure::Encode { source },
        })?;
    let callbacks = TrustedCallbacks { values: trusted };
    let params = standard_callback_params(&request, &callbacks, PrivacyContext::default())
        .map_err(|source| PassThroughError::Logging {
            source: LoggingFailure::CallbackParams {
                source: Box::new(source),
            },
        })?;
    Ok(TeamVars {
        params,
        trusted: callbacks.values,
    })
}
