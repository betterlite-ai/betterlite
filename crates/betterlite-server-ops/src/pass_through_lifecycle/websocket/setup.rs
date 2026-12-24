use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_auth::auth_request_models::sources::DispatchContext;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_logging::logging_pre_post::args::{AdditionalArgs, RawBody};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_pre_post::pre_call::{PreCall, pre_call};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::types::Messages;
use betterlite_logging::logging_state::updates::{CallUpdate, update_environment_variables};
use betterlite_logging::passthrough_logging_state::usage::PassThroughCallState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset, Utc};
use http::HeaderMap;
use indexmap::IndexMap;

use super::WebSocketRelay;
use super::call::{CallStart, RelayCall, key_record, upstream_headers};
use super::failure::SessionFailure;
use super::session::Session;
use crate::pass_through_lifecycle::request_prep::errors::{LoggingFailure, PassThroughError};
use crate::pass_through_lifecycle::request_prep::logging::{
    LoggingObjectSpec, PassThroughLoggingObject,
};
use betterlite_server_guardrails::failure_hook::lift::PASS_THROUGH_CALL_TYPE;
use betterlite_server_passthrough::pass_through_logging::log_payload::PassthroughLogPayload;
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::callbacks::resolve_team_callback_wiring;
use betterlite_server_passthrough::passthrough::request_context::{
    PassThroughInit, PassThroughKey, PassThroughKwargs, PassThroughRequest, PassthroughLoggingObj,
    init_pass_through_kwargs,
};

pub(super) const WEBSOCKET_MESSAGE: &str = "WebSocket connection";
pub(super) const WEBSOCKET_FUNCTION_ID: &str = "websocket_passthrough";
pub(super) const WEBSOCKET_METHOD: &str = "WEBSOCKET";
const UNKNOWN_MODEL: &str = "unknown";
pub(super) const UNKNOWN_USER: &str = "unknown";
const ROUTE_DESCRIPTION: &str = "websocket_passthrough";
const LITELLM_CALL_ID_KEY: &str = "litellm_call_id";

pub(super) fn setup(
    relay: &WebSocketRelay,
    call: &RelayCall<'_>,
    start: &CallStart,
) -> Result<Session, SessionFailure> {
    let (key, parent_span) = key_record(call.auth).map_err(SessionFailure::from)?;
    let client_headers = call.client.headers();
    let headers = upstream_headers(call.args, &client_headers, parent_span.as_ref());
    let wiring = resolve_team_callback_wiring(&relay.callbacks, &key.principal, ROUTE_DESCRIPTION);
    let payload = PassthroughLogPayload {
        url: call.args.target.clone(),
        request_method: Some(WEBSOCKET_METHOD.to_owned()),
        request_body: serde_json::to_value(JsonMap::new()).ok(),
        response_body: None,
        cost_per_request: call.args.cost_per_request,
    };
    let spec = LoggingObjectSpec {
        model: UNKNOWN_MODEL,
        message: WEBSOCKET_MESSAGE,
        stream: true,
        call_type: PASS_THROUGH_CALL_TYPE,
        start_time: start.start_time,
        call_id: &start.call_id,
        function_id: WEBSOCKET_FUNCTION_ID,
        team_callbacks: &wiring,
    };
    let logging = relay
        .deps
        .logs
        .create(&spec)
        .map_err(SessionFailure::from)?;
    let (kwargs, details) =
        init_kwargs(call, &key, payload, &client_headers, start).map_err(SessionFailure::from)?;
    apply_details(&logging, &details);
    apply_environment(&logging, &kwargs, &start.call_id).map_err(SessionFailure::from)?;
    let call_log = pre_call_of(&call.args.target, &headers);
    log_pre_call(&logging, &call_log).map_err(SessionFailure::from)?;
    Ok(session_of(start.start_time, headers, logging, kwargs))
}

// _init_kwargs_for_pass_through_endpoint: the WebSocket request stands in for the DummyRequest the Python builds
fn init_kwargs(
    call: &RelayCall<'_>,
    key: &PassThroughKey,
    payload: PassthroughLogPayload,
    headers: &HeaderMap,
    start: &CallStart,
) -> Result<(PassThroughKwargs, Metadata), PassThroughError> {
    let mut scratch = PassthroughLoggingObj::default();
    let paths = BTreeSet::new();
    let dispatch = DispatchContext {
        endpoint_marker: None,
        path_params: &paths,
    };
    let request = PassThroughRequest {
        url: &call.args.target,
        method: WEBSOCKET_METHOD,
        headers,
        deployment_model_info: None,
    };
    let init = PassThroughInit {
        request,
        user_api_key_dict: key,
        passthrough_logging_payload: payload,
        logging_obj: &mut scratch,
        parsed_body: Some(RequestData::new()),
        litellm_call_id: Some(start.call_id.clone()),
        dispatch: &dispatch,
    };
    let kwargs = init_pass_through_kwargs(init).map_err(|source| PassThroughError::Logging {
        source: LoggingFailure::Context { source },
    })?;
    Ok((kwargs, scratch.model_call_details))
}

// the logging object LiteLLM lets _init_kwargs write the payload on: the scratch copy is merged the same way
fn apply_details(logging: &PassThroughLoggingObject, details: &Metadata) {
    logging.object.edit(&mut |state| {
        for (name, value) in details {
            state.model_call_details.insert(name.clone(), value.clone());
        }
    });
}

fn apply_environment(
    logging: &PassThroughLoggingObject,
    kwargs: &PassThroughKwargs,
    call_id: &str,
) -> Result<(), PassThroughError> {
    let mut failure = None;
    logging.object.edit(&mut |state| {
        let update = CallUpdate {
            model: Some(UNKNOWN_MODEL.to_owned()),
            user: Some(UNKNOWN_USER.to_owned()),
            optional_params: IndexMap::new(),
            additional_params: IndexMap::new(),
        };
        if let Err(error) = update_environment_variables(state, &kwargs.litellm_params, update) {
            failure = Some(error);
        }
        state.model_call_details.insert(
            LITELLM_CALL_ID_KEY.to_owned(),
            Json::Text(call_id.to_owned()),
        );
    });
    failure.map_or_else(
        || Ok(()),
        |source| {
            Err(PassThroughError::Logging {
                source: LoggingFailure::State { source },
            })
        },
    )
}

fn pre_call_of(target: &str, headers: &IndexMap<String, String>) -> PreCall {
    PreCall {
        input: Json::List(Messages::Text(WEBSOCKET_MESSAGE.to_owned()).normalized()),
        model: None,
        additional_args: AdditionalArgs {
            api_base: Some(target.to_owned()),
            headers: Some(
                headers
                    .iter()
                    .map(|(name, value)| (name.clone(), Json::Text(value.clone())))
                    .collect(),
            ),
            complete_input_dict: Some(RawBody::Object(RequestData::new())),
            request_str: None,
            openai_sdk: None,
            passthrough: IndexMap::new(),
        },
    }
}

fn log_pre_call(
    logging: &PassThroughLoggingObject,
    call: &PreCall,
) -> Result<(), PassThroughError> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).map_err(redactor_error)?;
    let sink = TracingSink;
    let environment = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &redactor,
        log: &sink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: Utc::now().fixed_offset(),
    };
    let mut failure = None;
    logging.object.edit(&mut |state| {
        if let Err(error) = pre_call(state, call, &environment) {
            failure = Some(error);
        }
    });
    failure.map_or_else(
        || Ok(()),
        |source| {
            Err(PassThroughError::Logging {
                source: LoggingFailure::PreCall { source },
            })
        },
    )
}

const fn redactor_error(source: RedactionError) -> PassThroughError {
    PassThroughError::Logging {
        source: LoggingFailure::Redactor { source },
    }
}

fn session_of(
    start_time: DateTime<FixedOffset>,
    upstream_headers: IndexMap<String, String>,
    logging: Arc<PassThroughLoggingObject>,
    kwargs: PassThroughKwargs,
) -> Session {
    let payload = kwargs.passthrough_logging_payload.clone();
    Session {
        upstream_headers,
        logging,
        kwargs,
        overrides: Metadata::new(),
        messages: Vec::new(),
        setup_frame_seen: false,
        model: UNKNOWN_MODEL.to_owned(),
        start_time,
        state: PassThroughRequestState {
            call: PassThroughCallState::default(),
            payload,
        },
    }
}
