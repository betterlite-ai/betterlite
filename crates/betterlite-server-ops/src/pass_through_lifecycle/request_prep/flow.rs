use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::passthrough_logging_state::usage::PassThroughCallState;
use betterlite_models::passthrough_policies::query_merge::QueryParameters;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use http::header::HeaderMap;
use url::Url;

use super::errors::{LoggingFailure, PassThroughError, PrepareFailure};
use super::headers::upstream_headers;
use super::logging::{
    PassThroughLoggingObject, log_pre_call, pre_call_input, record_model_call_details,
    record_provider, update_logging_environment,
};
use super::query::{logging_url, merge_request_query, requested_query};
use super::steps::{
    apply_guardrails, initial_body, key_record, passthrough_model, resolve_stream_flag,
};
use super::types::{FailureContext, IncomingRequest, PassThroughArgs, PreparedRequest};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_server_passthrough::pass_through_logging::log_payload::PassthroughLogPayload;
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::get_endpoint_type;
use betterlite_server_passthrough::passthrough::multipart::is_multipart;
use betterlite_server_passthrough::passthrough::request_context::{
    PassThroughContextError, PassThroughKey, PassThroughKwargs,
};

pub(super) struct Inputs {
    pub(super) call_id: String,
    pub(super) url: Url,
    pub(super) key: PassThroughKey,
    pub(super) headers: HeaderMap,
    pub(super) requested_query: Option<QueryParameters>,
    pub(super) endpoint_type: EndpointType,
    pub(super) is_multipart: bool,
    pub(super) body: JsonMap,
    pub(super) guardrails_to_run: Vec<String>,
    pub(super) model: String,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) auth: UserAPIKeyAuth,
}

pub(super) struct Logged {
    pub(super) inputs: Inputs,
    pub(super) logging: Arc<PassThroughLoggingObject>,
    pub(super) body: JsonMap,
}

pub(super) struct InitRequest<'request> {
    pub(super) args: &'request PassThroughArgs,
    pub(super) req: &'request IncomingRequest,
    pub(super) inputs: &'request Inputs,
    pub(super) body: &'request JsonMap,
    pub(super) payload: &'request PassthroughLogPayload,
    pub(super) logging: &'request Arc<PassThroughLoggingObject>,
}

pub(super) struct Started {
    pub(super) inputs: Inputs,
    pub(super) body: JsonMap,
    pub(super) logging: Arc<PassThroughLoggingObject>,
    pub(super) timeout: Duration,
    pub(super) client: ProxiedClient,
    pub(super) payload: PassthroughLogPayload,
    pub(super) kwargs: PassThroughKwargs,
    pub(super) signed_raw_body: Option<Bytes>,
    pub(super) custom_llm_provider: Option<String>,
}

impl Started {
    fn into_prepared(
        self,
        url: Url,
        requested_query: Option<QueryParameters>,
        pre_call_url: String,
        stream: Option<bool>,
    ) -> PreparedRequest {
        PreparedRequest {
            call_id: self.inputs.call_id,
            url,
            logging_url: pre_call_url,
            upstream_headers: self.inputs.headers,
            requested_query,
            body: self.body,
            endpoint_type: self.inputs.endpoint_type,
            is_multipart: self.inputs.is_multipart,
            signed_raw_body: self.signed_raw_body,
            stream,
            start_time: self.inputs.start_time,
            logging_obj: self.logging,
            kwargs: self.kwargs,
            state: PassThroughRequestState {
                call: PassThroughCallState::default(),
                payload: self.payload,
            },
            client: self.client,
            custom_llm_provider: self.custom_llm_provider,
            guardrails_to_run: self.inputs.guardrails_to_run,
            auth: self.inputs.auth,
            timeout: self.timeout,
        }
    }
}

pub(super) struct Progress {
    pub(super) call_id: String,
    pub(super) url: Option<Url>,
    pub(super) body: Option<JsonMap>,
    pub(super) kwargs: Option<PassThroughKwargs>,
    pub(super) logging_obj: Option<Arc<PassThroughLoggingObject>>,
}

impl Progress {
    pub(super) const fn new(call_id: String) -> Self {
        Self {
            call_id,
            url: None,
            body: None,
            kwargs: None,
            logging_obj: None,
        }
    }

    pub(super) fn fail(&self, error: PassThroughError) -> PrepareFailure {
        PrepareFailure {
            error,
            context: Box::new(FailureContext {
                call_id: self.call_id.clone(),
                url: self.url.clone(),
                body: self.body.clone(),
                kwargs: self.kwargs.clone(),
                logging_obj: self.logging_obj.clone(),
            }),
        }
    }

    pub(super) fn context(&self, source: PassThroughContextError) -> PrepareFailure {
        self.fail(PassThroughError::Logging {
            source: LoggingFailure::Context { source },
        })
    }
}

pub(super) fn open(
    args: &PassThroughArgs,
    req: &IncomingRequest,
    auth: &UserAPIKeyAuth,
    url: Url,
    progress: &mut Progress,
) -> Result<Inputs, PrepareFailure> {
    let (key, parent_span) = key_record(auth).map_err(|error| progress.fail(error))?;
    let headers =
        upstream_headers(args, req, parent_span.as_ref()).map_err(|error| progress.fail(error))?;
    let requested_query = requested_query(args, req);
    let endpoint_type = get_endpoint_type(url.as_str(), args.custom_llm_provider.as_deref());
    let multipart =
        is_multipart(&req.headers) && args.custom_body.as_ref().is_none_or(JsonMap::is_empty);
    let mut body = initial_body(args, req, multipart).map_err(|error| progress.fail(error))?;
    progress.body = Some(body.clone());
    let guardrails_to_run =
        apply_guardrails(&mut body, &key, args).map_err(|error| progress.fail(error))?;
    progress.body = Some(body.clone());
    let model = passthrough_model(&body);
    let start_time = Utc::now().fixed_offset();
    Ok(Inputs {
        call_id: progress.call_id.clone(),
        url,
        key,
        headers,
        requested_query,
        endpoint_type,
        is_multipart: multipart,
        body,
        guardrails_to_run,
        model,
        start_time,
        auth: auth.clone(),
    })
}

pub(super) fn close_call(
    args: &PassThroughArgs,
    mut started: Started,
    progress: &mut Progress,
    redactor: &Redactor,
) -> Result<PreparedRequest, PrepareFailure> {
    let (url, requested_query) = merge_request_query(
        args,
        started.inputs.url.clone(),
        started.inputs.requested_query.clone(),
    );
    started.inputs.url = url.clone();
    started.inputs.requested_query.clone_from(&requested_query);
    progress.url = Some(url.clone());
    let pre_call_url = logging_url(&url, requested_query.as_ref());
    let call = pre_call_input(&started.body, &pre_call_url, &started.inputs.headers)
        .map_err(|error| progress.fail(error))?;
    log_pre_call(&started.logging, &call, redactor).map_err(|error| progress.fail(error))?;
    let stream =
        resolve_stream_flag(&started.body, args.stream).map_err(|error| progress.fail(error))?;
    Ok(started.into_prepared(url, requested_query, pre_call_url, stream))
}

pub(super) fn record_details(
    args: &PassThroughArgs,
    logging: &PassThroughLoggingObject,
    details: &Metadata,
    kwargs: &PassThroughKwargs,
    inputs: &Inputs,
) -> Result<(), PassThroughError> {
    record_model_call_details(logging, details);
    if let Some(provider) = args.custom_llm_provider.as_deref() {
        record_provider(logging, provider, &kwargs.litellm_params);
    }
    update_logging_environment(
        logging,
        &inputs.model,
        &kwargs.litellm_params,
        &inputs.call_id,
    )
}
