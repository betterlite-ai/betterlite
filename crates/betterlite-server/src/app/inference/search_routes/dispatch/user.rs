mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Executor, Search};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError,
};

use super::super::access::grant_failure;
use super::super::pipeline::SearchSteps;
use super::super::provider::{SearchClient, ToolProvider};
use super::super::refusal;
use crate::app::inference::user_router::UserRouter;
use crate::guardrails::callback_caps::errors::ProxyHookError;

pub(super) async fn search(
    steps: &SearchSteps,
    config: Json,
    mut args: RequestMap,
    key: &UserAPIKeyAuth,
) -> Result<Json, ProxyHookError> {
    let user = steps.users.build_for_call(config).await.map_err(refusal)?;
    let router = user
        .router
        .get()
        .ok_or_else(|| ProxyHookError::Other("missing user router".to_owned()))?;
    // factory_function binds these separately and the search adapter receives only kwargs.
    args.shift_remove("custom_llm_provider");
    args.shift_remove("client");
    steps
        .routed(&router, args, key, Some(&user))
        .await
        .map_err(|error| steps.failure(&error.class))
}

// The adapter keeps selection failures unclassified for retries and passes only their text to the route.
fn selection_failure(message: &str) -> bool {
    let missing = message.starts_with("Search tool '")
        && message.ends_with("' not found in router.search_tools");
    let provider = message
        .starts_with("search_provider not found in litellm_params for search tool '")
        && message.ends_with('\'');
    missing || provider
}

struct AuthorizedSearch {
    provider: ToolProvider,
    hop: SearchHop,
}

pub(super) async fn run(
    owner: &UserRouter,
    provider: ToolProvider,
    mut run: FallbackRun,
) -> Result<AsyncAnswer, RouterError> {
    // The top-level lists already live on the run. Only target overrides belong in the hop request.
    run.request.shift_remove("fallbacks");
    run.request.shift_remove("context_window_fallbacks");
    run.request.shift_remove("content_policy_fallbacks");
    let attempt = Arc::new(AuthorizedSearch {
        provider,
        hop: SearchHop::from(owner),
    });
    owner
        .search_fallbacks
        .run(Box::new(run), Arc::<AuthorizedSearch>::clone(&attempt))
        .await
        .map_err(|mut error| {
            error.class = attempt.hop.exhausted(error.class);
            error
        })
}

#[async_trait]
impl AsyncAttempt for AuthorizedSearch {
    fn delegate_nested_fallbacks(&self) -> bool {
        true
    }

    async fn call(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let Some(Json::Text(group)) = request.get("model") else {
            return Err(RouterError::from("a search hop requires a tool name"));
        };
        self.provider.check_target(group).await.map_err(|error| {
            let failure = grant_failure(error);
            self.hop.record(&failure.class, true);
            failure
        })?;
        let caller = Arc::clone(&self.provider.caller);
        let executor = Arc::<SearchClient>::clone(&self.provider.client);
        self.hop.run(request, caller, executor).await
    }
}

#[derive(Default)]
struct HopFailures {
    first: Option<ErrorClass>,
    denied: bool,
}

struct SearchHop {
    search: Arc<dyn Search>,
    failures: Mutex<HopFailures>,
}

impl From<&UserRouter> for SearchHop {
    fn from(owner: &UserRouter) -> Self {
        Self {
            search: Arc::clone(&owner.calls.call_types.search),
            failures: Mutex::default(),
        }
    }
}

impl SearchHop {
    fn record(&self, class: &ErrorClass, denied: bool) {
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        failures.first.get_or_insert_with(|| class.clone());
        failures.denied |= denied;
    }

    async fn run(
        &self,
        mut args: RequestMap,
        caller: Arc<UserAPIKeyAuth>,
        executor: Executor,
    ) -> Result<AsyncAnswer, RouterError> {
        // model is the walk's current group, while search_tool_name still names the initial tool.
        args.shift_remove("search_tool_name");
        args.shift_remove("_target_order");
        args.insert("disable_fallbacks".to_owned(), Json::Bool(true));
        let request = GenericRequest {
            call_type: "asearch".to_owned(),
            args,
            caller: Some(caller),
            logging: None,
        };
        let outcome = self
            .search
            .search(request, executor)
            .await
            .map_err(|error| {
                let class = error.class();
                if !matches!(class, ErrorClass::Unclassified(_)) {
                    self.record(&class, false);
                }
                RouterError::from(class)
            })?;
        let GenericOutcome::Json(body) = outcome else {
            return Err(RouterError::from("expected a search object"));
        };
        Ok(AsyncAnswer::Response(Box::new(body)))
    }

    fn exhausted(&self, class: ErrorClass) -> ErrorClass {
        let ErrorClass::Unclassified(context) = class else {
            return class;
        };
        if !selection_failure(&context.message) {
            return ErrorClass::Unclassified(context);
        }
        // A later rejection must not hide a failure from an already authorized provider.
        let mut failures = self.failures.lock().unwrap_or_else(PoisonError::into_inner);
        if failures.denied
            && let Some(first) = failures.first.take()
        {
            return first;
        }
        ErrorClass::BadRequest(Box::new(ResponseDetails::from(*context)))
    }
}
