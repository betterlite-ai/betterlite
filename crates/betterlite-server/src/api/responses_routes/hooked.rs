use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_error::envelope::WireField;
use betterlite_openai::openai_base_config::Object;
use chrono::{DateTime, FixedOffset, Utc};

use super::answer::{CalledRequest, RequestLog};
use super::blocked::hook_answer;
use super::dispatch::Dispatched;
use super::handler::Planned;
use crate::api::responses_read_routes::error::{failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::pre_call::step_port::PreCallOutput;
use crate::routes::chat::call_hooks::{CallFailure, Hooked, RouteHooks};

// _process_llm_request around one create: the deferral flag, during_call_hook beside the call, then the success status
pub(super) async fn call(
    planned: Planned,
    mut prepared: PreCallOutput,
) -> Result<(ResponsesResult, CalledRequest), Box<Response>> {
    let Planned {
        create,
        provider,
        exit,
        hooks,
    } = planned;
    let streaming = create.stream == Some(true);
    let deferring = Mutex::new(prepared.logging);
    exit.defer_for_guardrails(&deferring, streaming).await;
    let logging = deferring
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let call_id = logging.litellm_call_id.clone();
    let dispatched = Dispatched::new(provider, logging);
    let stamped = async {
        let answer = dispatched.execute(create).await;
        answer.map(|created| (created, Utc::now().fixed_offset()))
    };
    let result = hooks.during(&mut prepared.data, &call_id, stamped).await;
    // the request's state is back in the route's hands, shared with the exit that logs its success
    let log = dispatched.logged(exit);
    let (created, answered_at) = match result {
        Ok(answered) => answered,
        Err(CallFailure::Hook(error)) => return Err(Box::new(hook_answer(error, streaming))),
        Err(CallFailure::Call(error)) => return Err(Box::new(dispatch_failure(error, &call_id))),
    };
    let called = served(log, hooks, prepared.data, answered_at)?;
    Ok((created, called))
}

// a served call hands the answer its success log and the hooks over the request data
fn served(
    kept_log: Option<RequestLog>,
    hooks: RouteHooks,
    data: Object,
    answered_at: DateTime<FixedOffset>,
) -> Result<CalledRequest, Box<Response>> {
    let Some(log) = kept_log else {
        let kept = internal("the Responses call kept its logging state");
        return Err(Box::new(kept));
    };
    let hooked = Hooked {
        hooks,
        data,
        logging: Arc::clone(&log.state),
        answered_at,
    };
    Ok(CalledRequest {
        log,
        hooked,
        headers: HeaderMap::new(),
    })
}

fn dispatch_failure(error: DispatchError, call_id: &str) -> Response {
    let failure = if let DispatchError::Rejected {
        status,
        error_type,
        param,
        code,
        message,
    } = error
    {
        ProviderFailure {
            status,
            message,
            error_type: if error_type.is_empty() {
                ProviderFailure::status(status, String::new()).error_type
            } else {
                WireField::Text(error_type)
            },
            param: param.map_or(WireField::Null, WireField::Text),
            code: WireField::Text(code),
        }
    } else {
        ProviderFailure::status(500, error.to_string())
    };
    failure_response(&failure, Some(call_id))
}
