use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::anthropic::ModelInfoLookup;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::compaction_history::contracts::{ModelLimits, Surface};
use betterlite_router::compaction_history::error::ErrorKind;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::router_info::{
    SuppliedDeployment, get_router_model_info,
};
use betterlite_router::router_compaction::RouterCompaction;
use betterlite_router::router_compaction::error::{RouterCompactionError, SummaryError};
use betterlite_router::router_compaction::port::{
    CompactionCall, CompactionPort, CompactorDeployment, Target,
};
use betterlite_router::static_eligibility::tokens::{
    TokenCountError, TokenCounter, TokenPayload, count_request_tokens,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Compaction;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use futures_util::FutureExt as _;

use super::error_classes::context;
use super::errors::{list, text};
use super::routing::ToolCallViews;
use super::routing_helpers::group_deployments;
use crate::proxy_router::model_info::{InstalledRouter, RouterModelInfoLookup as _};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

// B336's compact_to_fit for RouterCompletion's chat attempt, which carries no compaction state, executor or caller.
pub struct CompactionAdapter {
    pub source: Arc<dyn RouterSource>,
    pub tool_calls: Arc<dyn ToolCallViews>,
    pub tokens: Arc<dyn TokenCounter + Send + Sync>,
}

// litellm.supports_anthropic_compaction: get_model_info over the router's cost map, where only an explicit true counts
pub(super) struct RouterFlags<'router> {
    pub(super) router: &'router ProxyRouter,
}

impl ModelInfoLookup for RouterFlags<'_> {
    type Error = Infallible;

    fn supports_anthropic_compaction(
        &self,
        model: &str,
        custom_llm_provider: &str,
    ) -> impl Future<Output = Result<Option<bool>, Infallible>> + Send {
        let info = self.router.model_info(model, Some(custom_llm_provider));
        let flag = info.map(|fields| {
            matches!(
                fields.get("supports_anthropic_compaction"),
                Some(Json::Bool(true))
            )
        });
        ready(Ok(flag))
    }
}

// the Router compaction reads: the pre-call counter over the caller's tool-call view, the model list and the flags
pub(super) struct RouterPort<'router> {
    pub(super) router: &'router ProxyRouter,
    pub(super) flags: RouterFlags<'router>,
    pub(super) tokens: &'router (dyn TokenCounter + Send + Sync),
    pub(super) tool_calls: Arc<DualLocalCache>,
}

// get_router_model_info's max_input_tokens and max_output_tokens for one deployment
#[must_use]
pub(super) fn deployment_limits(
    router: &ProxyRouter,
    model_info: &JsonObject,
    litellm_params: &JsonObject,
) -> ModelLimits {
    let installed = InstalledRouter::new(router);
    let catalog = CatalogSnapshot {
        catalog: &installed.snapshot,
    };
    let supplied = SuppliedDeployment {
        model_info,
        litellm_params: Some(litellm_params),
    };
    let model = text(litellm_params, "model").unwrap_or_default();
    let mut keys = ModelCostKeys::default();
    let read = get_router_model_info(
        &installed.metadata(&catalog),
        Some(supplied),
        model,
        None,
        &mut keys,
    );
    let info = read.now_or_never().and_then(Result::ok).flatten();
    let field = |key: &str| {
        info.as_ref()?.get(key).and_then(|value| match value {
            Json::Number(number) => number.as_i64(),
            Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
        })
    };
    ModelLimits {
        max_input_tokens: field("max_input_tokens"),
        max_output_tokens: field("max_output_tokens"),
    }
}

#[async_trait]
impl<'router> CompactionPort for RouterPort<'router> {
    type Error = TokenCountError;
    type Lookup = RouterFlags<'router>;

    fn lookup(&self) -> &RouterFlags<'router> {
        &self.flags
    }

    fn deployments(&self, model_name: &str) -> Vec<CompactorDeployment> {
        let snapshot = self.router.catalog_snapshot();
        let rows = group_deployments(&snapshot, model_name);
        rows.into_iter()
            .map(|spec| CompactorDeployment {
                limits: deployment_limits(self.router, &spec.model_info, &spec.litellm_params),
                litellm_params: spec.litellm_params,
            })
            .collect()
    }

    async fn count(&self, payload: &RequestMap) -> Result<i64, TokenCountError> {
        let messages = payload.get("messages").and_then(|value| {
            if let Json::List(items) = value {
                Some(items.as_slice())
            } else {
                None
            }
        });
        let tools = list(payload, "tools");
        let request = TokenPayload {
            messages,
            input: payload
                .get("input")
                .filter(|value| !matches!(value, Json::Null)),
            instructions: text(payload, "instructions"),
            system: payload.get("system"),
            tools: &tools,
            tool_calls: &self.tool_calls,
        };
        let counted = count_request_tokens(&request, self.tokens).await?;
        Ok(i64::try_from(counted).unwrap_or(i64::MAX))
    }
}

type Status400 = fn(Box<ResponseDetails<400>>) -> ErrorClass;

// _reject's and the loopback's BadRequestError, _unavailable's and _pre_call_checks' ContextWindowExceededError, all with llm_provider ""
#[must_use]
pub(super) fn router_error(
    error: &RouterCompactionError<TokenCountError>,
    model: &str,
) -> RouterError {
    let compaction = match error {
        RouterCompactionError::Compaction(compaction) => Some(compaction),
        RouterCompactionError::Summary(summary) => match summary.as_ref() {
            SummaryError::Incomplete(compaction) => Some(compaction),
            SummaryError::Executor(_)
            | SummaryError::Dispatch(_)
            | SummaryError::Timeout(_)
            | SummaryError::Response(_) => None,
        },
        RouterCompactionError::Admission(_)
        | RouterCompactionError::Count(_)
        | RouterCompactionError::Privacy(_) => None,
    };
    let (class, message, origin): (Status400, String, &str) =
        if let RouterCompactionError::Admission(exceeded) = error {
            let message = format!("litellm._pre_call_checks: {exceeded}");
            (ErrorClass::ContextWindowExceeded, message, model)
        } else if let RouterCompactionError::Summary(summary) = error
            && let SummaryError::Executor(failed) = summary.as_ref()
        {
            (ErrorClass::BadRequest, failed.to_string(), model)
        } else if let Some(found) = compaction {
            // a Conversion failure is the transform's own plain exception
            let class: Status400 = match found.kind {
                ErrorKind::Rejected => ErrorClass::BadRequest,
                ErrorKind::Unavailable => ErrorClass::ContextWindowExceeded,
                ErrorKind::Conversion => return RouterError::from(found.reason.clone()),
            };
            (class, found.to_string(), found.model.as_str())
        } else {
            return RouterError::from(error.to_string());
        };
    let details = ResponseDetails::<400>::from(context(message, Some(origin), ""));
    RouterError::from(class(Box::new(details)))
}

#[async_trait]
impl Compaction for CompactionAdapter {
    async fn compact(
        &self,
        deployment: &Deployment,
        request: RequestMap,
        _surface: &str,
    ) -> Result<RequestMap, RouterError> {
        let router = self.source.current()?;
        let port = RouterPort {
            router: &router,
            flags: RouterFlags { router: &router },
            tokens: self.tokens.as_ref(),
            tool_calls: self.tool_calls.view(None),
        };
        let limits = deployment_limits(&router, &deployment.model_info, &deployment.litellm_params);
        // without a compaction state nothing is armed, so the admission check and the summary privacy never run
        let call = CompactionCall {
            port: &port,
            target: Target {
                limits,
                pre_call_checks: false,
            },
            privacy: PrivacyContext::default(),
            summarizing: None,
        };
        let service = RouterCompaction {
            turn_off_message_logging: false,
        };
        let model = text(&request, "model").unwrap_or_default().to_owned();
        service
            .compact_to_fit(&call, request, Some(Surface::Chat))
            .await
            .map_err(|error| router_error(&error, &model))
    }
}
