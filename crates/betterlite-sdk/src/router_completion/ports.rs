use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};

use super::types::{
    AsyncAnswer, AsyncAttempt, Deployment, DeploymentSlot, FallbackRun, Picked, PreparedHidden,
    PromptCalls, RetryFailure, RouterChains, RouterError, RouterService, RouterStream, Selection,
    StreamTakeover, SyncAnswer, SyncAttempt,
};
use crate::call_setup::RequestMap;

// B016's Router.async_get_available_deployment and its sync facade, B364's static eligibility checks and B016's content filter.
#[async_trait]
pub trait Routing: Send + Sync {
    fn has_pre_routing(&self) -> bool {
        false
    }
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError>;
    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError>;
    // The pick plus the request keys the route rewrote, for a caller that owns the request and replays it
    async fn select_editing(&self, selection: &Selection<'_>) -> Result<Picked, RouterError> {
        Ok(Picked {
            deployment: self.select(selection).await?,
            edits: RequestMap::new(),
            removed: Vec::new(),
        })
    }
    // Router._acompletion's pick, whose failure carries the model a pre-routing hook stamped before the route failed
    async fn select_for_retry(&self, selection: &Selection<'_>) -> Result<Picked, RetryFailure> {
        self.select_with_input(selection, selection.3.get("input"))
            .await
            .map_err(|failure| failure.retry)
    }
    // The explicit input argument can be absent even when kwargs contains input (moderation).
    async fn select_with_input(
        &self,
        selection: &Selection<'_>,
        _input: Option<&Json>,
    ) -> Result<Picked, SelectionFailure> {
        self.select_editing(selection)
            .await
            .map_err(SelectionFailure::from)
    }
    fn model_names_contains(&self, model: &str) -> bool;
    fn has_model_id(&self, model: &str) -> bool;
    async fn check(&self, deployment: &Deployment, request: &RequestMap)
    -> Result<(), RouterError>;
    async fn check_sync(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<(), RouterError>;
    fn blocks(&self, model: &str, response: &Json, request: &RequestMap) -> bool;
}

// Only passthrough continues with kwargs after a failed pick. Keep those arguments out of the logged retry error.
pub struct SelectionFailure {
    pub retry: RetryFailure,
    pub rewritten: Option<Box<RequestMap>>,
}

impl From<RouterError> for SelectionFailure {
    fn from(error: RouterError) -> Self {
        Self {
            retry: RetryFailure::from(error),
            rewritten: None,
        }
    }
}

// B017's _set_deployment_num_retries_on_exception and _set_failed_deployment_id_on_exception.
pub trait ErrorStamps: Send + Sync {
    fn stamp(&self, error: &mut RouterError, deployment: &Deployment, request: &RequestMap);

    // the attempt request's pre-routing stamps, which the fallback walk's lookup reads after a failure
    fn pre_routing_stamps(&self, _request: &RequestMap) -> HookStamps {
        HookStamps::default()
    }
}

// the pick and the routed model_group a pre-routing hook left in the attempt's metadata, a dict Python's attempt shares with the fallback walk
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookStamps {
    pub selection: Option<String>,
    pub model_group: Option<String>,
}

// The router's effective settings before default_litellm_params, in seconds.
#[derive(Clone, Copy)]
pub struct CompletionTimeouts {
    pub timeout: f64,
    pub explicit_timeout: bool,
    pub stream_timeout: Option<f64>,
    pub request_timeout: Option<f64>,
}

impl CompletionTimeouts {
    pub const PACKAGE_DEFAULT: Self = Self {
        timeout: RequestTimeout::DEFAULT_SECONDS,
        explicit_timeout: false,
        stream_timeout: None,
        request_timeout: None,
    };
}

// B310's fallback walk, which runs each hop through B017's retry loop before moving on.
#[async_trait]
pub trait FallbackRuns: Send + Sync {
    fn update(&self, model: &str, request: &mut RequestMap) -> Result<(), RouterError>;
    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError>;
    async fn run_sync(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn SyncAttempt>,
    ) -> Result<SyncAnswer, RouterError>;
    // a walk with no live router behind it has no runtime chains, so the settings chains stand
    fn router_chains(&self) -> RouterChains {
        RouterChains::default()
    }

    fn router_timeouts(&self) -> CompletionTimeouts {
        CompletionTimeouts::PACKAGE_DEFAULT
    }
}

// B311's _acompletion_streaming_iterator, which owns the deployment slot until the stream ends.
pub trait StreamWrappers: Send + Sync {
    fn wrap(&self, takeover: Box<StreamTakeover>) -> Box<dyn RouterStream>;
}

// B311's fallback stream helpers: partial usage, usage combining, the commit check and header adoption.
pub trait FallbackStreamHelpers: Send + Sync {
    fn partial_usage(&self, chunks: &[Json]) -> Option<JsonObject>;
    fn combine_usage(
        &self,
        fallback: &JsonObject,
        partial: &JsonObject,
    ) -> Result<JsonObject, RouterError>;
    fn has_generated_content(&self, chunks: &[Json]) -> bool;
    fn prepare_hidden(&self, hidden: JsonObject) -> PreparedHidden;
    fn adopted_hidden(&self, prepared: &PreparedHidden) -> Option<(JsonObject, JsonObject)>;
    fn apply_to_item(&self, item: &mut Json, prepared: &PreparedHidden);
}

// B323's reasoning steps over the selected deployment.
pub trait ReasoningSteps: Send + Sync {
    fn drop_effort(&self, deployment: &Deployment, model: &str, request: &mut RequestMap);
    fn params(&self, deployment: &Deployment, request: &RequestMap) -> JsonObject;
}

// B336's compact_to_fit: one handle per routed call, which keeps the call's compaction state across its attempts.
pub trait Compaction: Send + Sync {
    fn begin(&self, surface: &str) -> Arc<dyn CallCompaction>;
}

// The pre-routing hook's arm_compaction, the pre-call checks' compaction_pending and each attempt's compact_to_fit.
#[async_trait]
pub trait CallCompaction: Send + Sync {
    async fn arm(
        &self,
        group: &str,
        request: &RequestMap,
        messages: &Json,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<(), RouterError>;
    fn pending(&self, request: &RequestMap) -> bool;
    async fn compact(
        &self,
        deployment: &Deployment,
        request: RequestMap,
    ) -> Result<RequestMap, RouterError>;
}

// B346's Router.schedule_acompletion, which starts the queued call once the queue admits it.
#[async_trait]
pub trait Schedulers: Send + Sync {
    async fn schedule(
        &self,
        request: RequestMap,
        priority: i64,
        call: Arc<dyn AsyncAttempt>,
    ) -> Result<AsyncAnswer, RouterError>;
}

// B397's async_service_success_hook and Router._track_deployment_metrics.
pub trait RouterMetrics: Send + Sync {
    fn service_success(
        &self,
        service: RouterService,
        start: DateTime<FixedOffset>,
        end: DateTime<FixedOffset>,
    );
    fn track_deployment(&self, deployment: &Deployment);
}

// B303's _update_kwargs_with_deployment, _get_client and the deployment slot.
pub trait DeploymentClients: Send + Sync {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError>;
    fn sync_client(&self, deployment: &Deployment, request: &RequestMap) -> Json;
    fn async_client(&self, deployment: &Deployment, request: &RequestMap) -> Json;
    fn slot(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<Option<Box<dyn DeploymentSlot>>, RouterError>;
}

// B8466's Router._is_prompt_management_model and Router._prompt_management_factory.
#[async_trait]
pub trait PromptManagement: Send + Sync {
    fn is_prompt_management_model(&self, model: &str) -> bool;
    async fn factory(
        &self,
        calls: PromptCalls<'_>,
        request: RequestMap,
    ) -> Result<AsyncAnswer, RouterError>;
}

pub trait ApiBaseLookup: Send + Sync {
    fn api_base(&self, model: &str, litellm_params: &JsonObject) -> Option<String>;
}
