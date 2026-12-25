use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::dispatch::error::DispatchError;
use betterlite_anthropic::native_compaction::dispatch::{ChatCall, CompactionRouter, dispatch};
use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_router::router_compaction::port::SummaryDispatch;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{AsyncAnswer, CallCounts, RouterError};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use tokio::sync::OnceCell;

use super::error::CompactionPortError;

struct Bound {
    parts: Weak<RouterCompletionParts>,
    settings: Arc<RouterSettings>,
    counters: Arc<Mutex<BTreeMap<String, CallCounts>>>,
}

// llms/compaction.py's dispatch with no executor: the summary goes back through the router that holds the adapter
#[derive(Default)]
pub struct RouterSummary {
    bound: OnceCell<Bound>,
}

impl RouterSummary {
    // the adapter is one of the router's parts, so a strong handle here would be a cycle that never frees them
    pub fn bind(&self, router: &RouterCompletion) {
        drop(self.bound.set(Bound {
            parts: Arc::downgrade(&router.parts),
            settings: Arc::clone(&router.settings),
            counters: Arc::clone(&router.counters),
        }));
    }

    fn router(&self) -> Result<RouterCompletion, RouterError> {
        let bound = self
            .bound
            .get()
            .ok_or_else(|| RouterError::from("the compaction summary router is not bound"))?;
        let parts = bound
            .parts
            .upgrade()
            .ok_or_else(|| RouterError::from("the compaction summary router was dropped"))?;
        Ok(RouterCompletion {
            parts,
            settings: Arc::clone(&bound.settings),
            counters: Arc::clone(&bound.counters),
        })
    }
}

struct ChildRouter(RouterCompletion);

impl CompactionRouter for ChildRouter {
    type Error = RouterError;

    // RouterCompletion's handles only speak chat, and RouterGeneric's stay unarmed
    fn aanthropic_messages(
        &self,
        _payload: &Mapping,
    ) -> impl Future<Output = Result<Mapping, RouterError>> + Send {
        ready(Err(RouterError::from(
            "RouterCompletion compacts through its chat completion only",
        )))
    }

    fn acompletion(
        &self,
        call: &ChatCall<'_>,
    ) -> impl Future<Output = Result<Mapping, RouterError>> + Send {
        let mut request = RequestMap::new();
        request.insert(String::from("model"), Json::Text(call.model.to_owned()));
        request.insert(String::from("messages"), Json::List(call.messages.to_vec()));
        request.insert(String::from("stream"), Json::Bool(false));
        for (key, value) in &call.options {
            request.insert((*key).to_owned(), (*value).clone());
        }
        async move {
            let AsyncAnswer::Response(body) = self.0.acompletion(request, None, None).await? else {
                return Err(RouterError::from("the compaction summary call streamed"));
            };
            match *body {
                Json::Object(fields) => Ok(fields),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                    Err(RouterError::from(
                        "the compaction summary answer is not an object",
                    ))
                }
            }
        }
    }
}

#[async_trait]
impl SummaryDispatch for RouterSummary {
    type Error = CompactionPortError;

    async fn dispatch(
        &self,
        protocol: CompactionProtocol,
        payload: &Mapping,
        _privacy: PrivacyContext,
    ) -> Result<Mapping, CompactionPortError> {
        let child = ChildRouter(self.router().map_err(CompactionPortError::Summary)?);
        dispatch(&child, protocol, payload)
            .await
            .map_err(|error| match error {
                DispatchError::Payload { source } => {
                    CompactionPortError::Summary(RouterError::from(source.to_string()))
                }
                DispatchError::Router { source } => CompactionPortError::Summary(source),
            })
    }

    fn exceeds_window(&self, error: &CompactionPortError) -> bool {
        matches!(
            error,
            CompactionPortError::Summary(child) if matches!(child.class, ErrorClass::ContextWindowExceeded(_))
        )
    }
}
