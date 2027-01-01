mod tests;

use std::sync::Arc;

use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::usage::PassThroughCallState;
use betterlite_models::decisions::Json;
use betterlite_router::jev_classifier::logging::{JevLogError, JevLogRecord, JevResponseObserver};
use betterlite_server_ops::pass_through_lifecycle::handler::logging::call_log_snapshot;
use betterlite_server_ops::pass_through_lifecycle::request_prep::errors::PassThroughError;
use betterlite_server_ops::pass_through_lifecycle::request_prep::logging::{
    LoggingObjectFactory, LoggingObjectSpec, PassThroughLoggingObject, SuccessJob,
    SuccessQueueError, submit_success, update_logging_environment,
};
use betterlite_server_passthrough::pass_through_logging::log_payload::PassthroughLogPayload;
use betterlite_server_passthrough::pass_through_logging::success_completion::exchange::{
    ExchangeBody, UpstreamExchange,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::callbacks::TeamCallbackWiring;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http::{HeaderMap, Method};
use indexmap::IndexMap;
use serde::Serialize;
use thiserror::Error;
use url::Url;

use crate::passthrough_runtime::PassThroughRuntime;

// HttpJevClassifierClient._log_response over the proxy's pass-through success path and its logging worker
pub struct ProxyJevObserver {
    pub runtime: Arc<PassThroughRuntime>,
    pub logs: Arc<dyn LoggingObjectFactory>,
    // the litellm_call_id source, uuid4 in production
    pub call_id: fn() -> String,
}

// _log_response calls the typesafe normalizer itself, so the job routes on the default base no other branch or early exit claims
const TYPESAFE_ROUTE: &str = "https://api.typesafe.ai/v1/systemone";

#[derive(Debug, Error)]
enum ObserveError {
    #[error(transparent)]
    Logging(#[from] PassThroughError),
    #[error(transparent)]
    Queue(#[from] SuccessQueueError),
    #[error("the Jev log body cannot be encoded: {0}")]
    Body(#[from] serde_json::Error),
    #[error("the Jev response url is not valid: {0}")]
    Url(#[from] url::ParseError),
    #[error("the Jev logging object was released before its success job")]
    Released,
}

// the request_body _log_response hands the typesafe normalizer
#[derive(Serialize)]
struct ModelBody<'body> {
    model: &'body str,
}

impl JevResponseObserver for ProxyJevObserver {
    fn observe(&self, record: &JevLogRecord) -> Result<(), JevLogError> {
        self.log(record).map_err(|error| {
            tracing::warn!("JEV response logging failed ({error})");
            JevLogError::Dispatch {
                message: error.to_string(),
            }
        })
    }
}

impl ProxyJevObserver {
    fn log(&self, record: &JevLogRecord) -> Result<(), ObserveError> {
        let params = log_params(record);
        let call_id = (self.call_id)();
        // Logging(kwargs=params) reads its session id and callback params from these kwargs
        let team = TeamCallbackWiring {
            success_callbacks: None,
            failure_callbacks: None,
            logging_kwargs: Some(params.clone()),
        };
        let logging = self.logs.create(&LoggingObjectSpec {
            model: &record.model,
            message: &record.message_content,
            stream: false,
            call_type: record.call_type,
            start_time: DateTime::<Utc>::from(record.started_at).fixed_offset(),
            call_id: &call_id,
            function_id: record.function_id,
            team_callbacks: &team,
        })?;
        if let Some(trace_id) = &record.trace_id {
            logging.object.edit(&mut |state| {
                state.litellm_trace_id.clone_from(trace_id);
                state
                    .model_call_details
                    .insert("litellm_trace_id".to_owned(), Json::Text(trace_id.clone()));
            });
        }
        update_logging_environment(&logging, &record.model, &params, &call_id)?;
        // the pass-through update stamps user "unknown", and _log_response passes the parent's user instead
        let user = record
            .user
            .as_ref()
            .map_or(Json::Null, |name| Json::Text(name.clone()));
        logging.object.edit(&mut |state| {
            state.user.clone_from(&record.user);
            state
                .model_call_details
                .insert("user".to_owned(), user.clone());
        });
        let job = self.success_job(record, &logging, params)?;
        let binder = self.runtime.binder(None);
        submit_success(job, self.runtime.streaming.queue.as_ref(), binder.as_ref())?;
        Ok(())
    }

    fn success_job(
        &self,
        record: &JevLogRecord,
        logging: &PassThroughLoggingObject,
        params: IndexMap<String, Json>,
    ) -> Result<SuccessJob, ObserveError> {
        let body = serde_json::to_vec(&record.response_body)?;
        let model = serde_json::to_vec(&ModelBody {
            model: &record.request_body_model,
        })?;
        // a base may carry credentials in its userinfo, query or fragment, so the logged endpoint keeps none of them
        let mut endpoint = Url::parse(&mask_api_base(&record.url_route))?;
        endpoint.set_query(None);
        endpoint.set_fragment(None);
        Ok(SuccessJob {
            completion: Arc::clone(&self.runtime.completion),
            logging_obj: Arc::clone(&logging.object),
            call_log: call_log_snapshot(&logging.object).ok_or(ObserveError::Released)?,
            response_body: Some(serde_json::from_slice(&body)?),
            exchange: UpstreamExchange {
                status_code: record.status,
                response_headers: HeaderMap::new(),
                request_method: Method::POST,
                request_url: endpoint.clone(),
                request_headers: HeaderMap::new(),
                body: ExchangeBody::Bytes(Bytes::from(body)),
            },
            url_route: TYPESAFE_ROUTE.to_owned(),
            start_time: DateTime::<Utc>::from(record.started_at).fixed_offset(),
            end_time: DateTime::<Utc>::from(record.finished_at).fixed_offset(),
            request_body: serde_json::from_slice(&model)?,
            custom_llm_provider: Some(record.custom_llm_provider.to_owned()),
            state: PassThroughRequestState {
                call: PassThroughCallState::default(),
                payload: PassthroughLogPayload {
                    url: String::from(endpoint),
                    request_method: Some(Method::POST.as_str().to_owned()),
                    request_body: None,
                    response_body: None,
                    cost_per_request: None,
                },
            },
            kwargs: PassThroughLoggingKwargs { entries: params },
        })
    }
}

// _log_response's params: the forwarded metadata, the parent's session ids, then the effective logging flag
fn log_params(record: &JevLogRecord) -> IndexMap<String, Json> {
    let mut params = IndexMap::new();
    params.insert("metadata".to_owned(), Json::Object(record.metadata.clone()));
    let session = [
        ("litellm_session_id", &record.session_id),
        ("litellm_trace_id", &record.trace_id),
    ];
    for (key, value) in session {
        if let Some(id) = value {
            params.insert(key.to_owned(), Json::Text(id.clone()));
        }
    }
    params.insert(
        "turn_off_message_logging".to_owned(),
        record
            .turn_off_message_logging
            .map_or(Json::Null, Json::Bool),
    );
    params
}
