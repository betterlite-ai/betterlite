pub(crate) mod judge;

use std::sync::Arc;

use betterlite_guardrails::content_filter_inputs::images::{
    ImageDescriptionReply, ImageDescriptionRequest, ImageDescriptionResponse,
};
use betterlite_guardrails::judge::call::{
    JudgeCompletionRequest, JudgeCompletionResponse, JudgeReply,
};
use betterlite_models::decisions::Json;
use betterlite_models::judge_primitives::provider_qualified::ProviderCache;
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use betterlite_server_guardrails::guardrail_dispatch::router_kinds::completion::GuardCompletion;
use betterlite_server_guardrails::guardrail_dispatch::router_kinds::error::GuardCompletionError;
use betterlite_server_inference::judge_targets::dispatcher::{JudgeDispatcher, JudgeResolver};
use betterlite_server_inference::judge_targets::error::JudgeCallError;
use betterlite_server_inference::judge_targets::judge_acompletion;
use betterlite_server_inference::judge_targets::router::JudgeRouter;
use futures_util::future::BoxFuture;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Number;
use thiserror::Error;

use self::judge::{LiveJudgeRouter, SdkJudge};
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::SdkAsyncTarget;
use crate::app::inference::router_completion::{RouterPortError, router_completion};
use crate::state::ServerState;

// judge_target's inputs, which the decision model resolves through too
pub(crate) struct JudgeLookup {
    pub(crate) router: LiveJudgeRouter,
    // the bundled names judge_target reads before a router loads
    pub(crate) tables: CatalogTables,
}

pub(crate) struct RouterGuardCompletion {
    // shared with the decision model, which resolves its model through the same lookup
    pub(crate) judge: Arc<JudgeLookup>,
    pub(crate) sdk: SdkJudge,
}

// What fails between the guardrail's request and the router's chat answer
#[derive(Debug, Error)]
enum CallFault {
    #[error("the completion body could not be encoded or read: {0}")]
    Body(serde_json::Error),
    #[error("{0}")]
    Judge(Box<JudgeCallError>),
    #[error("could not initialize router completion: {0}")]
    Setup(Arc<RouterPortError>),
    #[error("{0}")]
    Router(Box<RouterError>),
    #[error("the image model answered with a stream")]
    Streamed,
}

// content_filter._process_images: the system prompt, then the image as the user's only part
#[derive(Serialize)]
struct DescribeImage<'call> {
    model: &'call str,
    messages: (SystemText<'call>, UserImage<'call>),
    stream: bool,
}

#[derive(Serialize)]
struct SystemText<'call> {
    role: &'static str,
    content: &'call str,
}

#[derive(Serialize)]
struct UserImage<'call> {
    role: &'static str,
    content: [ImagePart<'call>; 1],
}

#[derive(Serialize)]
struct ImagePart<'call> {
    #[serde(rename = "type")]
    kind: &'static str,
    image_url: ImageUrl<'call>,
}

#[derive(Serialize)]
struct ImageUrl<'call> {
    url: &'call str,
}

impl RouterGuardCompletion {
    pub(crate) fn from_state(state: &Arc<ServerState>) -> Self {
        let sdk = Client::from_server(state)
            .map(|client| SdkAsyncTarget {
                client: Arc::new(client),
            })
            .map_err(Arc::new);
        Self {
            judge: Arc::new(JudgeLookup {
                router: LiveJudgeRouter {
                    handle: Arc::clone(&state.shared.router),
                    completion: router_completion(state).map_err(Arc::new),
                },
                tables: CatalogTables::new(Arc::clone(&state.shared.bundled_catalog)),
            }),
            sdk: SdkJudge(sdk),
        }
    }
}

// _run_judge's messages and its response_format, temperature and metadata, in that order
fn judge_arguments(
    request: &JudgeCompletionRequest,
) -> Result<(Vec<Json>, IndexMap<String, Json>), serde_json::Error> {
    let messages = serde_json::to_value(&request.messages).and_then(serde_json::from_value)?;
    let response_format =
        serde_json::to_value(request.response_format).and_then(serde_json::from_value)?;
    let metadata = request
        .metadata
        .iter()
        .map(|(key, value)| (key.clone(), Json::Text(value.clone())))
        .collect();
    let params = IndexMap::from([
        (String::from("response_format"), response_format),
        (
            String::from("temperature"),
            Json::Number(Number::from(request.temperature)),
        ),
        (String::from("metadata"), Json::Object(metadata)),
    ]);
    Ok((messages, params))
}

// The request body content_filter._process_images sends, as router arguments
fn image_arguments(request: &ImageDescriptionRequest) -> Result<RequestMap, serde_json::Error> {
    let body = DescribeImage {
        model: &request.model,
        messages: (
            SystemText {
                role: "system",
                content: request.system_prompt,
            },
            UserImage {
                role: "user",
                content: [ImagePart {
                    kind: "image_url",
                    image_url: ImageUrl {
                        url: &request.image_url,
                    },
                }],
            },
        ),
        stream: false,
    };
    serde_json::to_value(body).and_then(serde_json::from_value)
}

// A non-streaming call answers one body; a stream is closed and refused
pub(super) async fn answer_body(answer: AsyncAnswer) -> Option<Box<Json>> {
    match answer {
        AsyncAnswer::Response(body) => Some(body),
        AsyncAnswer::Stream(mut source) => {
            source.close().await;
            None
        }
    }
}

// every failure but the router's own answer is the server's, so it reads as a 500
impl From<CallFault> for GuardCompletionError {
    fn from(fault: CallFault) -> Self {
        let status_code = match &fault {
            CallFault::Router(error) => error.class.metadata().status_code,
            CallFault::Body(_)
            | CallFault::Judge(_)
            | CallFault::Setup(_)
            | CallFault::Streamed => 500,
        };
        Self::Failed {
            status_code,
            message: fault.to_string(),
        }
    }
}

impl GuardCompletion for RouterGuardCompletion {
    fn judge<'call>(
        &'call self,
        request: &'call JudgeCompletionRequest,
    ) -> BoxFuture<'call, Result<JudgeCompletionResponse, GuardCompletionError>> {
        Box::pin(async move {
            let (messages, params) = judge_arguments(request).map_err(CallFault::Body)?;
            let current = self.judge.router.handle.get();
            let context = current.as_ref().map_or_else(
                || self.judge.tables.context(),
                |router| router.lookup.resolution(),
            );
            // a provider cache answers for one resolution context, and the router behind this one can change between calls
            let cache = ProviderCache::default();
            let live: &dyn JudgeRouter = &self.judge.router;
            let dispatcher = JudgeDispatcher {
                resolver: JudgeResolver {
                    router: current.is_some().then_some(live),
                    cache: &cache,
                    context: &context,
                },
                sdk: &self.sdk,
            };
            let answer = judge_acompletion(&dispatcher, &request.model, messages, None, params)
                .await
                .map_err(|error| CallFault::Judge(Box::new(error)))?;
            let reply: ChatResponse =
                serde_json::from_value(serde_json::to_value(answer).map_err(CallFault::Body)?)
                    .map_err(CallFault::Body)?;
            let choices = reply.choices.into_iter();
            Ok(JudgeCompletionResponse {
                choices: choices
                    .map(|choice| JudgeReply {
                        content: choice.message.content,
                    })
                    .collect(),
            })
        })
    }

    fn describe_image<'call>(
        &'call self,
        request: &'call ImageDescriptionRequest,
    ) -> BoxFuture<'call, Result<ImageDescriptionResponse, GuardCompletionError>> {
        Box::pin(async move {
            let service = self
                .judge
                .router
                .completion
                .as_ref()
                .map_err(|error| CallFault::Setup(Arc::clone(error)))?;
            let arguments = image_arguments(request).map_err(CallFault::Body)?;
            let answer = Box::pin(service.acompletion(arguments))
                .await
                .map_err(|error| CallFault::Router(Box::new(error)))?;
            let reply = answer_body(answer).await.ok_or(CallFault::Streamed)?;
            let described: ChatResponse =
                serde_json::from_value(serde_json::to_value(reply).map_err(CallFault::Body)?)
                    .map_err(CallFault::Body)?;
            let choices = described.choices.into_iter();
            Ok(ImageDescriptionResponse {
                choices: choices
                    .map(|choice| ImageDescriptionReply {
                        content: choice.message.content,
                    })
                    .collect(),
            })
        })
    }

    fn has_router(&self) -> bool {
        self.judge.router.handle.get().is_some()
    }
}
