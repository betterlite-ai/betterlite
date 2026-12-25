use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::dispatch::error::DispatchError;
use betterlite_anthropic::native_compaction::dispatch::{ChatCall, CompactionRouter, dispatch};
use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_router::router_compaction::port::SummaryDispatch;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_completion::types::{AsyncAnswer, CallCounts, RouterError};
use betterlite_sdk::router_completion::{RouterCompletion, RouterCompletionParts, RouterSettings};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::support::router_from_generic;
use tokio::sync::OnceCell;

use super::error::CompactionPortError;

const UNBOUND: &str = "the compaction summary router is not bound";
const DROPPED: &str = "the compaction summary router was dropped";
const STREAMED: &str = "the compaction summary call streamed";

struct Bound {
    parts: Weak<RouterCompletionParts>,
    settings: Arc<RouterSettings>,
    counters: Arc<Mutex<BTreeMap<String, CallCounts>>>,
}

// llms/compaction.py's dispatch with no executor: the summary goes back through the router that holds the adapter
#[derive(Default)]
pub struct RouterSummary {
    bound: OnceCell<Bound>,
    // each RouterCalls build adds its RouterGeneric over the one cached completion, and any live one can answer
    generics: Mutex<Vec<Weak<RouterGeneric>>>,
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

    // RouterGeneric's parts hold the completion that holds this adapter, so it is kept weakly as well
    pub fn bind_generic(&self, router: &Arc<RouterGeneric>) {
        let mut generics = self.generics.lock().unwrap_or_else(PoisonError::into_inner);
        generics.retain(|kept| kept.strong_count() > 0);
        generics.push(Arc::downgrade(router));
    }

    fn router(&self) -> Result<RouterCompletion, RouterError> {
        let bound = self.bound.get().ok_or_else(|| RouterError::from(UNBOUND))?;
        let parts = bound
            .parts
            .upgrade()
            .ok_or_else(|| RouterError::from(DROPPED))?;
        Ok(RouterCompletion {
            parts,
            settings: Arc::clone(&bound.settings),
            counters: Arc::clone(&bound.counters),
        })
    }

    fn generic(&self) -> Result<Arc<RouterGeneric>, RouterError> {
        let generics = self.generics.lock().unwrap_or_else(PoisonError::into_inner);
        if generics.is_empty() {
            return Err(RouterError::from(UNBOUND));
        }
        generics
            .iter()
            .find_map(Weak::upgrade)
            .ok_or_else(|| RouterError::from(DROPPED))
    }
}

fn summary_fields(body: Json) -> Result<Mapping, RouterError> {
    match body {
        Json::Object(fields) => Ok(fields),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => Err(
            RouterError::from("the compaction summary answer is not an object"),
        ),
    }
}

struct ChildRouter<'summary>(&'summary RouterSummary);

impl CompactionRouter for ChildRouter<'_> {
    type Error = RouterError;

    // llms/compaction.py hands the payload to the router's own aanthropic_messages with custom_llm_provider and client None
    fn aanthropic_messages(
        &self,
        payload: &Mapping,
    ) -> impl Future<Output = Result<Mapping, RouterError>> + Send {
        let mut request = RequestMap::new();
        request.insert(String::from("custom_llm_provider"), Json::Null);
        request.insert(String::from("client"), Json::Null);
        request.extend(payload.clone());
        async move {
            let router = self.0.generic()?;
            let outcome = router
                .anthropic_messages(request)
                .await
                .map_err(router_from_generic)?;
            let GenericOutcome::Json(body) = outcome else {
                return Err(RouterError::from(STREAMED));
            };
            summary_fields(body)
        }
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
            let router = self.0.router()?;
            let AsyncAnswer::Response(body) = router.acompletion(request, None, None).await? else {
                return Err(RouterError::from(STREAMED));
            };
            summary_fields(*body)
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
        dispatch(&ChildRouter(self), protocol, payload)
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
