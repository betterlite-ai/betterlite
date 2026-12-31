use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::{
    RequestData, StreamItem as GuardItem,
};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_core::routes::catalog::{CATALOG, RouteCatalog};
use betterlite_guardrails::unified_dispatch::registry::TranslationRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use bytes::Bytes;
use futures_util::StreamExt as _;

use self::stages::StageLog;
use super::hooks::hook_failure;
use super::native::prepare_records;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pipeline_executor::executor::translation::NoEndpointTranslation;
use crate::guardrails::proxy_stream_wrapper::chain::ProxyStreamWrapper;
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, UpstreamError};
use crate::guardrails::proxy_stream_wrapper::serve_log::ParkedStreamLogging;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::stream_guardrails::{StreamGuardrails, stream_guardrails};
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::stream_chunks::{ChunkKind, StreamChunk, StreamItem};

mod stages;

const HIDDEN_PARAMS: &str = "_hidden_params";

// What one wrapped stream owns, since the items outlive the call that wraps them
pub(super) struct WrapInput {
    pub(super) logging: Arc<ProxyLogging>,
    pub(super) parking: Option<Arc<RequestParking>>,
    pub(super) key: UserAPIKeyAuth,
    // the tool-call view of that key, which the pipeline gate's guardrails read beside its principal
    pub(super) tool_calls: Arc<DualLocalCache>,
    pub(super) request_data: JsonObject,
}

// What the two ends of the wrapper share: the guardrails see LiteLLM's items, the generator gets its own back
#[derive(Clone)]
pub(super) struct Crossing {
    // a chunk coming out takes the kind of the latest one that went in, Plain as a guardrail's own dict is
    pub(super) latest: Arc<Mutex<ChunkKind>>,
    // the wrapper carries a provider failure on as its message only, so the rest waits here
    pub(super) upstream: Arc<Mutex<Option<StreamFailure>>>,
}

// async_post_call_streaming_iterator_hook: raw frames go through the guardrails too, never around them
pub(super) fn guarded_items(input: WrapInput, items: ItemStream) -> ItemStream {
    let crossing = Crossing {
        latest: Arc::new(Mutex::new(ChunkKind::Plain)),
        upstream: Arc::new(Mutex::new(None)),
    };
    async_stream::stream! {
        let mut parts = match wrap_parts(&input).await {
            Ok(owned) => owned,
            Err(error) => {
                yield Err(hook_failure(&error));
                return;
            }
        };
        let logging = input.parking.as_deref().map(|parking| StageLog {
            parking,
            pending: Mutex::new(None),
        });
        let wrapper = ProxyStreamWrapper {
            callbacks: &parts.guards,
            pipelines: &parts.guards,
            runner: &parts.guards,
            registry: &parts.registry,
            routes: &parts.routes,
            principal: &parts.principal,
            tool_calls: &input.tool_calls,
            request_route: parts.route.as_deref(),
            logging: logging.as_ref().map(|log| -> &dyn ParkedStreamLogging { log }),
            live_data: input.parking.as_deref().map(|parking| &parking.request_data),
        };
        let upstream = items.map(|item| crossing.inbound(item));
        let mut guarded = pin!(wrapper.wrap(upstream, &parts.key_fields, &mut parts.data));
        loop {
            let item = guarded.next().await;
            if let (Some(log), None | Some(Err(_))) = (&logging, &item) {
                log.flush();
            }
            let Some(chunk) = item else { break };
            yield crossing.outbound(chunk);
        }
    }
    .boxed()
}

// Everything the wrapper borrows, owned by the stream that runs it
struct WrapParts {
    guards: StreamGuardrails,
    registry: TranslationRegistry<NoEndpointTranslation>,
    routes: RouteCatalog,
    principal: Principal,
    key_fields: UserApiKey,
    data: RequestData,
    // user_api_key_dict.request_route, which picks the translation a stream needs
    route: Option<String>,
}

// The caller's key and the request data as the guardrails read them, with the guardrails listed now
async fn wrap_parts(input: &WrapInput) -> Result<WrapParts, ProxyHookError> {
    let key_fields: UserApiKey = convert(&input.key)?;
    let mut data: RequestData = convert(&input.request_data)?;
    if input.parking.is_some() {
        prepare_records(&mut data);
    }
    let route = if let Some(GuardrailValue::Text(text)) = key_fields.get("request_route") {
        Some(text.clone())
    } else {
        None
    };
    let projection = Projection {
        auth_method: AuthMethod::ApiKey,
        issuer: None,
        subject_fallback: None,
        scopes: &[],
        credential_ref: None,
        network: None,
    };
    Ok(WrapParts {
        guards: stream_guardrails(&input.logging).await,
        // B10342 puts the unified translation registry on ProxyLogging; until then no pipeline gates a stream
        registry: TranslationRegistry {
            entries: Vec::new(),
        },
        routes: pinned_routes(),
        principal: principal_from_key(&input.key, projection),
        key_fields,
        data,
        route,
    })
}

// a catalog that no longer parses leaves every route untranslated, and the stream stays guarded
fn pinned_routes() -> RouteCatalog {
    match RouteCatalog::parse(CATALOG) {
        Ok(catalog) => catalog,
        Err(error) => {
            tracing::error!(%error, "the pinned route metadata catalog does not parse");
            RouteCatalog {
                source: String::new(),
                call_types: Vec::new(),
                routes: Vec::new(),
            }
        }
    }
}

impl Crossing {
    pub(super) fn inbound(
        &self,
        item: Result<StreamItem, StreamFailure>,
    ) -> Result<GuardItem, UpstreamError> {
        let failure = match item.and_then(|entered| self.entered(entered)) {
            Ok(guard_item) => return Ok(guard_item),
            Err(failure) => failure,
        };
        let message = failure.message.clone();
        *self.upstream.lock().unwrap_or_else(PoisonError::into_inner) = Some(failure);
        Err(UpstreamError { message })
    }

    fn entered(&self, item: StreamItem) -> Result<GuardItem, StreamFailure> {
        match item {
            StreamItem::Chunk(chunk) => self.chunk_in(&chunk).map_err(|error| hook_failure(&error)),
            StreamItem::Bytes(bytes) => Ok(GuardItem::Bytes(bytes.to_vec())),
            StreamItem::Text(text) => Ok(GuardItem::Json(GuardrailValue::Text(text))),
        }
    }

    // A chunk goes in as the dict LiteLLM's guardrails read, its hidden params under _hidden_params
    fn chunk_in(&self, chunk: &StreamChunk) -> Result<GuardItem, ProxyHookError> {
        *self.latest.lock().unwrap_or_else(PoisonError::into_inner) = chunk.kind;
        let mut body: BTreeMap<String, GuardrailValue> = convert(&chunk.body)?;
        body.insert(HIDDEN_PARAMS.to_owned(), convert(&chunk.hidden)?);
        Ok(GuardItem::Json(GuardrailValue::Object(body)))
    }

    pub(super) fn outbound(
        &self,
        item: Result<GuardItem, StreamWrapError>,
    ) -> Result<StreamItem, StreamFailure> {
        match item {
            Ok(GuardItem::Json(GuardrailValue::Object(body))) => self
                .chunk_out(body)
                .map(StreamItem::Chunk)
                .map_err(|error| hook_failure(&error)),
            Ok(GuardItem::Json(GuardrailValue::Text(text))) => Ok(StreamItem::Text(text)),
            Ok(GuardItem::Bytes(bytes)) => Ok(StreamItem::Bytes(Bytes::from(bytes))),
            Ok(GuardItem::Json(
                other @ (GuardrailValue::Null
                | GuardrailValue::Boolean(_)
                | GuardrailValue::SignedInteger(_)
                | GuardrailValue::UnsignedInteger(_)
                | GuardrailValue::Decimal(_)
                | GuardrailValue::Array(_)),
            )) => {
                let text = serde_json::to_string(&other).unwrap_or_default();
                let message = format!(
                    "the stream guardrails returned {text}, which is no chunk, frame or text"
                );
                Err(hook_failure(&ProxyHookError::Other(message)))
            }
            Err(error) => Err(self.failed(&error)),
        }
    }

    // A dict out of the guardrails is a chunk again, its _hidden_params split back out
    fn chunk_out(
        &self,
        mut body: BTreeMap<String, GuardrailValue>,
    ) -> Result<StreamChunk, ProxyHookError> {
        let hidden = match body.remove(HIDDEN_PARAMS) {
            Some(value) => convert(&value)?,
            None => JsonObject::new(),
        };
        Ok(StreamChunk {
            body: convert(&body)?,
            kind: *self.latest.lock().unwrap_or_else(PoisonError::into_inner),
            hidden,
        })
    }

    // A provider failure comes back whole; any other wrapper error keeps only its message
    fn failed(&self, error: &StreamWrapError) -> StreamFailure {
        let message = error.to_string();
        let upstream = self
            .upstream
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match upstream {
            Some(failure) if failure.message == message => failure,
            Some(_) | None => hook_failure(&ProxyHookError::Other(message)),
        }
    }
}
