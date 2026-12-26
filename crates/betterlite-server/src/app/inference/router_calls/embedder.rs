use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_principal_metadata::principal::{
    UserKeyLogMetadata, logged_api_key,
};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope};
use betterlite_sdk::router_single_calls::{AsyncCall, RouterSingleCalls};
use betterlite_semantic::{EmbedError, Embedder, Vector};
use serde::{Deserialize, Serialize};

use super::error::RouterCallsError;
use super::{RouterCalls, router_calls};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::route_hooks::pre_call_hook;
use crate::state::ServerState;

const METADATA: &str = "metadata";

// router_embedder's inputs: the router's calls and the proxy's pre-call hooks.
pub struct RouterEmbedder {
    pub(super) logging: Arc<ProxyLogging>,
    pub(super) calls: RouterCalls,
}

// One embedding model embedded for one caller, as router_embedder's closure.
pub struct RouterModelEmbedder {
    logging: Arc<ProxyLogging>,
    single: Arc<RouterSingleCalls>,
    model: String,
    caller: UserAPIKeyAuth,
}

// embedding_spend_metadata: the sanitized key facts, plus the logged key under user_api_key.
#[derive(Serialize)]
struct SpendMetadata<'key> {
    #[serde(flatten)]
    logged: UserKeyLogMetadata,
    user_api_key: Option<&'key str>,
}

// _EmbeddingRequest: the /embeddings-shaped request the pre-call hooks hand back, other keys ignored.
#[derive(Serialize, Deserialize)]
struct EmbeddingRequest {
    model: String,
    input: Vec<String>,
    metadata: RequestMap,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    embedding: Vector,
}

#[derive(Deserialize)]
struct EmbeddingData {
    data: Vec<EmbeddingItem>,
}

pub fn router_embedder(state: &Arc<ServerState>) -> Result<RouterEmbedder, RouterCallsError> {
    Ok(RouterEmbedder {
        logging: Arc::clone(&state.shared.proxy_logging),
        calls: router_calls(state)?,
    })
}

impl RouterEmbedder {
    #[must_use]
    pub fn embedder(&self, embedding_model: &str, caller: UserAPIKeyAuth) -> RouterModelEmbedder {
        RouterModelEmbedder {
            logging: Arc::clone(&self.logging),
            single: Arc::clone(&self.calls.single),
            model: String::from(embedding_model),
            caller,
        }
    }
}

impl RouterModelEmbedder {
    fn spend_metadata(&self) -> Result<RequestMap, EmbedError> {
        let principal: PrincipalFacts = serde_json::to_value(&self.caller)
            .and_then(serde_json::from_value)
            .map_err(|error| EmbedError::Other(error.to_string()))?;
        let spend = SpendMetadata {
            logged: UserKeyLogMetadata::from(&principal),
            user_api_key: logged_api_key(&principal),
        };
        serde_json::to_value(&spend)
            .and_then(serde_json::from_value)
            .map_err(|error| EmbedError::Other(error.to_string()))
    }

    // The request the pre-call hooks see, read back after them; a hook that drops or reshapes it fails the embedding.
    async fn hooked_request(&self, texts: &[String]) -> Result<EmbeddingRequest, EmbedError> {
        let request = EmbeddingRequest {
            model: self.model.clone(),
            input: texts.to_vec(),
            metadata: self.spend_metadata()?,
        };
        let data = serde_json::to_value(&request)
            .and_then(serde_json::from_value)
            .map_err(|error| EmbedError::Other(error.to_string()))?;
        let call_type = HookCallType::Known(CallType::Aembedding);
        let hooked = pre_call_hook(
            &self.logging,
            &self.caller,
            Some(data),
            call_type,
            EndpointType::Generic,
        )
        .await
        .map_err(hook_error)?
        .ok_or_else(|| EmbedError::Other(String::from("the pre-call hooks returned no request")))?;
        serde_json::to_value(&hooked)
            .and_then(serde_json::from_value)
            .map_err(|error| EmbedError::Other(error.to_string()))
    }
}

#[async_trait]
impl Embedder for RouterModelEmbedder {
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vector>, EmbedError> {
        let request = self.hooked_request(texts).await?;
        let input = Json::List(request.input.into_iter().map(Json::Text).collect());
        let mut arguments = RequestMap::new();
        arguments.insert(String::from(METADATA), Json::Object(request.metadata));
        let answer = self
            .single
            .async_call(
                &request.model,
                AsyncCall::Embedding(input),
                arguments,
                &AttemptScope::default(),
            )
            .await;
        answer_vectors(answer.map(async_body))
    }
}

// the vectors of a router embedding answer, which the route embedder decodes the same way; a stream is an error
pub(super) fn answer_vectors(
    answer: Result<Option<Box<Json>>, GenericError>,
) -> Result<Vec<Vector>, EmbedError> {
    // _embed_all catches provider exceptions even when they carry an HTTP status.
    let Some(body) = answer.map_err(|error| EmbedError::Other(error.to_string()))? else {
        return Err(EmbedError::Other(String::from(
            "the router answered an embedding with a stream",
        )));
    };
    let parsed: EmbeddingData = serde_json::to_value(&body)
        .and_then(serde_json::from_value)
        .map_err(|error| EmbedError::Other(error.to_string()))?;
    Ok(parsed.data.into_iter().map(|item| item.embedding).collect())
}

// an async answer's body, None when the router answered with a stream
pub(super) fn async_body(answer: AsyncAnswer) -> Option<Box<Json>> {
    match answer {
        AsyncAnswer::Response(body) => Some(body),
        AsyncAnswer::Stream(_) => None,
    }
}

// _embed_all re-raises HTTPException: the rate-limit hooks' ProxyRateLimitError and a guardrail rejection carry their status; a hook failure with no status ends the search as EmbeddingFailed.
fn hook_error(error: ProxyHookError) -> EmbedError {
    match error {
        ProxyHookError::Http { status, detail } => EmbedError::Http {
            status_code: status,
            detail,
        },
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => EmbedError::Http {
            status_code: status,
            detail: message,
        },
        ProxyHookError::Proxy(exception) => match exception.code.parse::<u16>() {
            Ok(status_code) => EmbedError::Http {
                status_code,
                detail: exception.message,
            },
            Err(_) => EmbedError::Other(exception.message),
        },
        raised @ (ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::ModifyResponse(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_)) => EmbedError::Other(raised.to_string()),
    }
}
