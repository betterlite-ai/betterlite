mod tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::{ResponseDetails, TimeoutDetails, TimeoutStatus};
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{FallbackRun, RetrySettings, run};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::{HopRequest, HopSource};
use betterlite_router::fallback_plans::chains::ProviderNames;
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Executor, Search};
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use rand::rngs::{StdRng, SysRng};
use rand::{Rng, SeedableRng as _};

use super::super::access::grant_failure;
use super::super::pipeline::SearchSteps;
use super::super::provider::{SearchClient, ToolProvider};
use super::super::refusal;
use super::Successors;
use crate::app::inference::user_router::{SearchFallbacks, UserRouter};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_router::router::ProxyRouter;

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

struct SearchHop {
    search: Arc<dyn Search>,
    denial: Option<ErrorClass>,
    provider_ran: Arc<AtomicBool>,
}

impl SearchHop {
    async fn run(
        &self,
        mut args: RequestMap,
        caller: Arc<UserAPIKeyAuth>,
        executor: Executor,
    ) -> Result<Response, RouterError> {
        // model is the walk's current group, while search_tool_name still names the initial tool.
        args.shift_remove("search_tool_name");
        // Only the outer walk can authorize the next target and share the attempted targets.
        args.insert("disable_fallbacks".to_owned(), Json::Bool(true));
        let request = GenericRequest {
            call_type: "asearch".to_owned(),
            args,
            caller: Some(caller),
            logging: None,
        };
        let tracked = Arc::new(TrackedProvider {
            executor,
            ran: Arc::clone(&self.provider_ran),
        });
        let outcome = self
            .search
            .search(request, tracked)
            .await
            .map_err(|error| RouterError::from(error.class()))?;
        let GenericOutcome::Json(Json::Object(body)) = outcome else {
            return Err(RouterError::from("expected a search object"));
        };
        Ok(Response::Object(body))
    }

    fn exhausted(self, class: ErrorClass) -> ErrorClass {
        let ErrorClass::Unclassified(context) = class else {
            return class;
        };
        if !selection_failure(&context.message) {
            return ErrorClass::Unclassified(context);
        }
        if !self.provider_ran.load(Ordering::Relaxed)
            && let Some(denied) = self.denial
        {
            return denied;
        }
        ErrorClass::BadRequest(Box::new(ResponseDetails::from(*context)))
    }
}

struct TrackedProvider {
    executor: Executor,
    ran: Arc<AtomicBool>,
}

#[async_trait]
impl GenericCallExecutor for TrackedProvider {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        self.ran.store(true, Ordering::Relaxed);
        self.executor.call(request).await
    }
}

struct AuthorizedSearch {
    provider: ToolProvider,
    tools: Arc<SearchToolList>,
    hop: SearchHop,
}

impl HopSource for AuthorizedSearch {
    type Dispatch<'hop> = SearchDispatch<'hop>;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        SearchDispatch { source: self, hop }
    }

    fn model_group_size(&self, model_group: &str) -> usize {
        self.tools
            .entries()
            .iter()
            .filter(|tool| tool.search_tool_name.as_deref() == Some(model_group))
            .count()
    }
}

struct SearchDispatch<'hop> {
    source: &'hop mut AuthorizedSearch,
    hop: &'hop HopRequest,
}

#[async_trait]
impl AttemptDispatch for SearchDispatch<'_> {
    type Response = Response;

    async fn attempt<R: Rng + Send>(
        &mut self,
        _request: AttemptRequest<'_>,
        _random: &mut R,
    ) -> Result<Response, AttemptFailure> {
        let provider = &self.source.provider;
        let hop = &mut self.source.hop;
        let result = match provider.check_target(&self.hop.model_group).await {
            Ok(()) => {
                let caller = Arc::clone(&provider.caller);
                let executor = Arc::<SearchClient>::clone(&provider.client);
                hop.run(self.hop.request.clone(), caller, executor).await
            }
            Err(error) => {
                let denial = grant_failure(error);
                hop.denial.get_or_insert_with(|| denial.class.clone());
                Err(denial)
            }
        };
        result.map_err(|error| {
            AttemptFailure::Provider(Box::new(ProviderFailure {
                error: error.class,
                deployment_id: None,
                deployment_num_retries: None,
                retry_after: None,
            }))
        })
    }

    // The search adapter already exhausted this tool, including all of its retries.
    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        Ok(Availability {
            healthy_deployments: 0,
            all_deployments: self.source.model_group_size(&self.hop.model_group),
            context_window_fallbacks: None,
            content_policy_fallbacks: None,
            regular_fallbacks: None,
        })
    }

    fn mock_rate_limit(&mut self, _model_group: &str) -> Result<(), ErrorClass> {
        Ok(())
    }
}

pub(super) async fn walk(
    owner: &UserRouter,
    router: &ProxyRouter,
    provider: ToolProvider,
    mut request: RequestMap,
) -> Result<AsyncAnswer, RouterError> {
    let source = AuthorizedSearch {
        provider,
        tools: Arc::clone(&router.search_tools),
        hop: SearchHop {
            search: Arc::clone(&owner.calls.call_types.search),
            denial: None,
            provider_ran: Arc::default(),
        },
    };
    let resolution = router.lookup.resolution();
    let names = ProviderNames {
        catalog: resolution.catalog,
        known_model_names: resolution.known_model_names,
        custom_providers: resolution.custom_providers,
        environment: resolution.environment,
        registry: &resolution.registry,
    };
    let response = source
        .execute(&owner.search_fallbacks, &names, &mut request)
        .await?;
    let Response::Object(fields) = response else {
        return Err(RouterError::from("expected a search object"));
    };
    Ok(AsyncAnswer::Response(Box::new(Json::Object(fields))))
}

impl AuthorizedSearch {
    async fn execute(
        mut self,
        config: &SearchFallbacks,
        names: &ProviderNames<'_>,
        request: &mut RequestMap,
    ) -> Result<Response, RouterError> {
        let caller = Arc::clone(&self.provider.caller);
        let plan = config
            .plan()
            .map_err(|error| RouterError::from(error.to_string()))?;
        let engine = FallbackRun {
            settings: &config.settings,
            names,
            retry: RetrySettings {
                router_num_retries: 0,
                policies: &config.policies,
                backoff: config.backoff,
                plan: &plan,
            },
            access: Some(&config.access),
            budget: Some(&config.budget),
            caller: Some(&caller),
            observers: &[],
            cooldown: None,
        };
        let mut random = StdRng::try_from_rng(&mut SysRng)
            .map_err(|error| RouterError::from(error.to_string()))?;
        let mut next = Successors::default();
        let result = run(&mut self, &mut next, request, &engine, &mut random).await;
        result.map_err(|error| {
            let class = next.original.unwrap_or_else(|| failure(&error));
            RouterError::from(self.hop.exhausted(class))
        })
    }
}

pub(super) fn failure(error: &FallbackError) -> ErrorClass {
    let class = error.class();
    let ErrorClass::Unclassified(context) = class else {
        return class;
    };
    if let FallbackError::Timeout(timeout) = error
        && let Some(status) = timeout.status_code()
    {
        return ErrorClass::Timeout(Box::new(TimeoutDetails {
            context: *context,
            original_status: TimeoutStatus(status),
        }));
    }
    if matches!(error, FallbackError::InvalidField { .. }) {
        return ErrorClass::BadRequest(Box::new(ResponseDetails::from(*context)));
    }
    ErrorClass::Unclassified(context)
}
