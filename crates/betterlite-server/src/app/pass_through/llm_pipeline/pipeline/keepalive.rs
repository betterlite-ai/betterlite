use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_passthrough::passthrough_processor::{BaseProcessCall, ProcessedReply};
use indexmap::IndexMap;

use super::{LlmPipeline, VERSION};
use crate::api::llm_api_exception::{HookTarget, LlmApiFailure, replaced};
use crate::app::pass_through::llm_pipeline::errors::{FailureContext, PassthroughFailure};
use crate::first_byte_sse::{
    HookRaised, LateFailureHook, ProducedResponse, StreamedResponse, open_sse_before_first_byte,
};
use crate::keepalive_interval::{DeploymentLookup, PingSetting, ttft_interval_for};
use crate::proxy_logging::state::ProxyLogging;
use crate::sse_error_frames::SseFailure;
use crate::state::ServerState;

const MEDIA_TYPE: &str = "text/event-stream";
const RELAY: &str = "pass-through";
// sse_error_payload's status for a failure that carries none
const INTERNAL: u16 = 500;

// the call's failure, kept for the route's except clause or for the late failure hook
type Stash = Arc<Mutex<Option<PassthroughFailure>>>;

// The call's borrowed parts, owned so the opened stream can drive the call after this function returns
struct OwnedCall {
    pipeline: LlmPipeline,
    record: IndexMap<String, JsonValue>,
    request: Parts,
    response_headers: HeaderMap,
    key: UserAPIKeyAuth,
    model: Option<String>,
    route_type: String,
}

// _audit_late_failure: post_call_failure_hook over self.data once a keepalive is on the wire; its HTTPException decides the frame
struct LateFailure {
    proxy_logging: Arc<ProxyLogging>,
    key: UserAPIKeyAuth,
    stash: Stash,
}

#[async_trait]
impl LateFailureHook for LateFailure {
    async fn late_failure(&self, _failure: &SseFailure) -> Result<Option<SseFailure>, HookRaised> {
        let stashed = self
            .stash
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let Some(PassthroughFailure { kind, context }) = stashed else {
            return Ok(None);
        };
        let mut data = context.data;
        let target = HookTarget {
            data: &mut data,
            key: &self.key,
            path: None,
            logging: None,
        };
        let answered = replaced(kind, target, &self.proxy_logging).await;
        Ok(Some(frame(&answered)))
    }
}

// ttft_keepalive_interval(self.data, llm_router): only for a streaming record, over the installed router's deployments
pub(super) fn ping_interval(
    state: &ServerState,
    record: &IndexMap<String, JsonValue>,
) -> Option<PingSetting> {
    let view = state.shared.router_views.current();
    let lookup = view.as_ref().map(|held| -> &dyn DeploymentLookup { held });
    let data = JsonValue::Object(record.clone().into_iter().collect());
    let keepalive = &state.config.sections.assistant_keepalive;
    // ast-grep-ignore: no-long-names - the shared config field retains its wire name
    let global = keepalive.sse_keepalive_ping_interval_seconds.as_ref();
    ttft_interval_for(lookup, &data, global)
        .map(|interval| PingSetting::Seconds(interval.as_secs_f64()))
}

// base_process_llm_request: open_sse_before_first_byte around _process_llm_request; a failure before the first ping stays the route's
pub(super) async fn kept_alive<Router>(
    pipeline: &LlmPipeline,
    call: &BaseProcessCall<'_, UserAPIKeyAuth, Router>,
    ping: PingSetting,
) -> Result<ProcessedReply, PassthroughFailure>
where
    Router: Sync,
{
    let stash: Stash = Arc::new(Mutex::new(None));
    let owned = OwnedCall {
        pipeline: pipeline.clone(),
        record: call.record.clone(),
        request: call.request.clone(),
        response_headers: call.response_headers.clone(),
        key: call.key.clone(),
        model: call.model.map(str::to_owned),
        route_type: call.route_type.to_owned(),
    };
    let late = Arc::new(LateFailure {
        proxy_logging: Arc::clone(&pipeline.state.shared.proxy_logging),
        key: call.key.clone(),
        stash: Arc::clone(&stash),
    });
    let produce = Box::pin(produced(owned, Arc::clone(&stash)));
    let opened = open_sse_before_first_byte(produce, Some(ping), MEDIA_TYPE, Some(late)).await;
    let refused = match opened {
        Ok(response) => return Ok(ProcessedReply::Streaming(response)),
        Err(refused) => refused,
    };
    let stashed = stash.lock().unwrap_or_else(PoisonError::into_inner).take();
    Err(stashed.unwrap_or_else(|| unopened(refused, call.record)))
}

// _process_llm_request on the owned call; a failure is stashed for the route or the late hook and framed for an opened stream
async fn produced(owned: OwnedCall, stash: Stash) -> Result<ProducedResponse, SseFailure> {
    let router: Option<&()> = None;
    let call = BaseProcessCall {
        record: &owned.record,
        request: &owned.request,
        response_headers: &owned.response_headers,
        key: &owned.key,
        router,
        model: owned.model.as_deref(),
        route_type: &owned.route_type,
    };
    let failed = match Box::pin(owned.pipeline.processed(&call)).await {
        Ok(reply) => return Ok(late_reply(reply, &owned.response_headers)),
        Err(failed) => failed,
    };
    let framed = frame(&failed.kind);
    *stash.lock().unwrap_or_else(PoisonError::into_inner) = Some(failed);
    Err(framed)
}

// _relay_late_response: a stream replays as it comes, any other reply reaches an opened stream as one frame
fn late_reply(reply: ProcessedReply, response_headers: &HeaderMap) -> ProducedResponse {
    match reply {
        ProcessedReply::Streaming(response) => {
            ProducedResponse::Streaming(StreamedResponse::relayed(response, RELAY))
        }
        ProcessedReply::Direct(response) => ProducedResponse::Plain(response),
        ProcessedReply::Upstream(upstream) => {
            ProducedResponse::Plain(upstream.into_response(response_headers))
        }
    }
}

// sse_error_payload reads the raw exception's own status_code, code, type, param and detail attributes
fn frame(failure: &LlmApiFailure) -> SseFailure {
    match failure {
        LlmApiFailure::Proxy(exception) => SseFailure::from(&**exception),
        LlmApiFailure::Http { status, detail, .. } => SseFailure {
            status_code: Some(*status),
            code: None,
            error_type: None,
            param: None,
            detail: Some(Box::new(detail.clone())),
            provider_specific_fields: None,
        },
        // httpx's HTTPStatusError carries none of them, so the frame is the default 500
        LlmApiFailure::Upstream { .. } => SseFailure {
            status_code: None,
            code: None,
            error_type: None,
            param: None,
            detail: None,
            provider_specific_fields: None,
        },
        LlmApiFailure::Other(plain) => SseFailure {
            status_code: plain.status,
            code: plain.openai_code.clone(),
            error_type: plain.error_type.clone(),
            param: plain.param.clone(),
            detail: None,
            provider_specific_fields: (!plain.provider_specific_fields.is_empty())
                .then(|| plain.provider_specific_fields.clone()),
        },
    }
}

// open_sse_before_first_byte's own refusal, when the media type is no header value, as the HTTPException it stands for
fn unopened(refused: SseFailure, record: &IndexMap<String, JsonValue>) -> PassthroughFailure {
    let kind = LlmApiFailure::Http {
        status: refused.status_code.unwrap_or(INTERNAL),
        detail: refused.detail.map_or(JsonValue::Null, |detail| *detail),
        headers: BTreeMap::new(),
    };
    let context = FailureContext {
        data: record.clone().into_iter().collect(),
        call_id: None,
        model_id: None,
        version: Some(VERSION.to_owned()),
    };
    PassthroughFailure {
        kind,
        context: Box::new(context),
    }
}
