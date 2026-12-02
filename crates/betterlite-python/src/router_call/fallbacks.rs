use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::loader::startup::process_environment;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_core::retry_after::{
    RetryAttempt, RetryTiming, calculate_retry_after, should_retry,
};
use betterlite_error::error::ErrorClass;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_router::cooldown_decisions::failure::FailureClass;
use betterlite_router::fallback_attempts::targets::{
    has_client_fallback_format, update_kwargs_before_fallbacks,
};
use betterlite_router::fallback_plans::chains::{ProviderNames, resolve_for_lookup_groups};
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::retry_policy::policy::{RetryCounts, RetryPolicies, RetryPolicy, plan};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::completion_call::ports::Sleeper;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::ports::FallbackRuns;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError, SyncAnswer, SyncAttempt,
};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use serde::de::DeserializeOwned;

use self::walk::{WalkState, take_controls};
use super::services::deployment::{LITELLM_METADATA, METADATA};
use super::services::routing::RouterRouting;

mod walk;

// Router.max_fallbacks defaults to litellm.ROUTER_MAX_FALLBACKS (litellm/router.py L1082-L1087).
pub(crate) const MAX_FALLBACKS: usize = 5;

// B310's walk: retries through the shared plan, then the configured fallback targets, most recent error last.
pub(crate) struct FallbackEngine {
    pub(crate) routing: Arc<RouterRouting>,
    pub(crate) sleeper: Arc<dyn Sleeper>,
    pub(crate) num_retries: i64,
    pub(crate) policies: RetryPolicies,
    names: FallbackNames,
}

// The tables fallback_plans reads to resolve a target model group, owned by the router instance.
struct FallbackNames {
    catalog: Arc<ModelCatalog>,
    known_model_names: BTreeSet<String>,
    custom_providers: BTreeSet<String>,
    environment: BTreeMap<String, String>,
    registry: JSONProviderRegistry,
}

impl FallbackEngine {
    pub(crate) fn new(
        routing: Arc<RouterRouting>,
        sleeper: Arc<dyn Sleeper>,
        num_retries: i64,
        policy: Option<RetryPolicy>,
    ) -> Self {
        Self {
            routing,
            sleeper,
            num_retries,
            policies: RetryPolicies {
                global: policy,
                model_group: BTreeMap::new(),
            },
            names: FallbackNames {
                catalog: BundledCatalog::default().get(),
                known_model_names: BTreeSet::new(),
                custom_providers: BTreeSet::new(),
                environment: process_environment(),
                registry: JSONProviderRegistry::load(),
            },
        }
    }

    // Router._update_kwargs_before_fallbacks with the request's own alias map.
    fn stamp_before_fallbacks(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        update_kwargs_before_fallbacks(request, model, &AliasMap::new(), metadata_key)
            .map_err(|error| RouterError::from(error.class()))
    }

    // The chain the error class selects: context window, content policy, then the regular fallbacks.
    fn targets(
        &self,
        run: &FallbackRun,
        group: &str,
        class: &ErrorClass,
    ) -> Result<Option<Vec<FallbackTarget>>, RouterError> {
        let mut configured = &run.fallbacks;
        if matches!(class, ErrorClass::ContextWindowExceeded(_))
            && !matches!(run.context_window_fallbacks, Json::Null)
        {
            configured = &run.context_window_fallbacks;
        } else if matches!(class, ErrorClass::ContentPolicyViolation(_))
            && !matches!(run.content_policy_fallbacks, Json::Null)
        {
            configured = &run.content_policy_fallbacks;
        }
        let Json::List(entries) = configured else {
            return Ok(None);
        };
        if entries.is_empty() {
            return Ok(None);
        }
        if has_client_fallback_format(Some(entries.as_slice())) {
            let targets = parse_json::<Vec<FallbackTarget>>(configured)?;
            return Ok(Some(targets));
        }
        let chain = parse_json::<Vec<FallbackChainEntry>>(configured)?;
        let lookup = lookup_groups(run, group);
        let looked_up: Vec<&str> = lookup.iter().map(String::as_str).collect();
        let names = self.names.provider_names();
        let found = resolve_for_lookup_groups(&chain, &looked_up, &names);
        Ok(found.map(|matched| matched.targets.into_iter().cloned().collect()))
    }

    // should_retry_this_error over the one deployment count and the chains this engine knows.
    fn retry_allowed(&self, run: &FallbackRun, class: &ErrorClass, group: &str) -> bool {
        if matches!(class, ErrorClass::ContextWindowExceeded(_))
            && !matches!(run.context_window_fallbacks, Json::Null)
        {
            return false;
        }
        if matches!(class, ErrorClass::ContentPolicyViolation(_))
            && !matches!(run.content_policy_fallbacks, Json::Null)
        {
            return false;
        }
        if matches!(class, ErrorClass::NotFound(_)) {
            return false;
        }
        if let Some(status) = class_status(class)
            && !should_retry(status)
            && status != 401
            && status != 403
        {
            return false;
        }
        if matches!(
            class,
            ErrorClass::Authentication(_) | ErrorClass::PermissionDenied(_)
        ) && self.routing.group_len(group) <= 1
        {
            return false;
        }
        true
    }

    pub(super) fn retry_count(
        &self,
        run: &FallbackRun,
        request_retries: Option<i64>,
        class: &ErrorClass,
        group: &str,
    ) -> i64 {
        let planned = plan(
            RetryCounts {
                request: request_retries,
                router: self.num_retries,
                deployment: None,
            },
            &self.policies,
            FailureClass::from(class),
            class_status(class),
            Some(group),
        );
        if planned.num_retries <= 0 {
            return 0;
        }
        if planned.policy_applies || self.retry_allowed(run, class, group) {
            planned.num_retries
        } else {
            0
        }
    }

    pub(super) async fn sleep_before_retry(&self, remaining: i64, max_retries: i64) {
        let attempt = RetryAttempt {
            remaining_retries: i32::try_from(remaining).unwrap_or(i32::MAX),
            max_retries: i32::try_from(max_retries).unwrap_or(i32::MAX),
            min_timeout: 0,
        };
        let seconds = calculate_retry_after(
            &RetryTiming::default(),
            &attempt,
            None,
            jiff::Timestamp::now(),
            rand::random::<f64>(),
        );
        if let Ok(duration) = std::time::Duration::try_from_secs_f64(seconds) {
            self.sleeper.sleep(duration).await;
        }
    }
}

impl FallbackNames {
    fn provider_names(&self) -> ProviderNames<'_> {
        ProviderNames {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: &self.registry,
        }
    }
}

// The lookup groups run_async_fallback reads, most specific first and never repeated.
fn lookup_groups(run: &FallbackRun, group: &str) -> Vec<String> {
    let metadata_key = metadata_key(&run.request);
    let mut groups = Vec::new();
    if let Some(Json::Object(metadata)) = run.request.get(metadata_key) {
        if let Some(Json::Text(stamped)) = metadata.get("model_group") {
            groups.push(stamped.clone());
        }
    }
    groups.push(group.to_owned());
    if let Some(Json::Object(metadata)) = run.request.get(metadata_key)
        && let Some(Json::Text(original)) = metadata.get("original_model_group")
        && !groups.contains(original)
    {
        groups.push(original.clone());
    }
    groups
}

// The metadata bucket a router call stamps: the generic routes use litellm_metadata.
pub(super) fn metadata_key(request: &RequestMap) -> &'static str {
    if request.contains_key("original_generic_function") {
        LITELLM_METADATA
    } else {
        METADATA
    }
}

fn parse_json<T>(value: &Json) -> Result<T, RouterError>
where
    T: DeserializeOwned,
{
    let text = serde_json::to_string(value).map_err(RouterError::from)?;
    serde_json::from_str(&text).map_err(|error| RouterError::from(error.to_string()))
}

#[async_trait]
impl FallbackRuns for FallbackEngine {
    fn update(&self, model: &str, request: &mut RequestMap) -> Result<(), RouterError> {
        self.stamp_before_fallbacks(model, request, METADATA)
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError> {
        let run = *run;
        let mut request = run.request.clone();
        let retries = take_controls(&mut request)?;
        self.walk_async(WalkState::new(run, request, retries), attempt)
            .await
    }

    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError> {
        let run = *run;
        let mut request = run.request.clone();
        let retries = take_controls(&mut request)?;
        self.walk_sync(WalkState::new(run, request, retries), attempt)
            .await
    }
}

#[async_trait]
impl GenericFallbacks for FallbackEngine {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        self.stamp_before_fallbacks(model, request, metadata_key)
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        let run = *run;
        let mut request = run.request.clone();
        let retries =
            take_controls(&mut request).map_err(|error| GenericError::from(error.class))?;
        self.walk_generic(WalkState::new(run, request, retries), attempt)
            .await
    }
}
