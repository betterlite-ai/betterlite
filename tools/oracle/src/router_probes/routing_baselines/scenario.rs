use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use betterlite_anthropic::cache_aware_routing::services::MinimumCacheTokens;
use betterlite_anthropic::cache_prediction_targets::plan_counting::ThinkingCacheSupport;
use betterlite_anthropic::cache_prediction_targets::target::WireRequest;
use betterlite_core::routes::CallType;
use betterlite_models::baseline_history::usage::Usage;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{CatalogTables, ResolutionContext};
use betterlite_models::source::CatalogStore;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_baselines::collector::{
    BaselineLog, BaselineRouter, CacheHit, Clock, Collector, CompletionEvent, PreCallRequest,
    RouteStamp, TokenCounter,
};
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use url::Url;

use super::baseline::resolve_baseline;
use super::fake::{Minimum, ProbeClock, ProbeCounter, ProbeRouter, Thinking};
use super::wire::{
    DeploymentInput, Input, Output, StepInput, StepKind, StepView, capture_view, observed, seconds,
};

const MESSAGES_PATH: &str = "/v1/messages";
const DEFAULT_BASE: &str = "https://api.anthropic.com";

fn deployment_spec(deployment: &DeploymentInput) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(deployment.model.clone()));
    for (name, value) in [
        ("api_key", deployment.api_key.as_deref()),
        ("api_base", deployment.api_base.as_deref()),
        (
            "custom_llm_provider",
            deployment.custom_llm_provider.as_deref(),
        ),
        ("base_model", deployment.base_model.as_deref()),
    ] {
        if let Some(text) = value {
            params.insert(name.to_owned(), Json::Text(text.to_owned()));
        }
    }
    let mut info = JsonObject::new();
    for (name, value) in [
        ("id", deployment.id.as_deref()),
        ("base_model", deployment.info_base_model.as_deref()),
    ] {
        if let Some(text) = value {
            info.insert(name.to_owned(), Json::Text(text.to_owned()));
        }
    }
    DeploymentSpec {
        model_name: deployment.model_name.clone(),
        litellm_params: params,
        model_info: info,
        extra: JsonObject::new(),
    }
}

fn route_deployment(input: &Input) -> Option<&DeploymentInput> {
    let route = input.route.as_ref()?;
    let id = route.baseline_deployment_id.as_str();
    input
        .deployments
        .iter()
        .find(|deployment| deployment.id.as_deref() == Some(id))
}

fn pre_call_request<'input>(
    input: &'input Input,
    route: Option<&'input RouteStamp>,
    step: &'input StepInput,
) -> PreCallRequest<'input> {
    PreCallRequest {
        route,
        call_type: CallType::AnthropicMessages,
        caller_hash: &input.caller_hash,
        metadata_session: None,
        session_id: step.session.as_deref(),
        call_session_id: None,
        internal_call: false,
        request_id: &input.request_id,
        started_at: seconds(step.started_millis),
    }
}

fn usage_of(step: &StepInput) -> Usage {
    Usage {
        prompt_tokens: step.prompt_tokens,
        completion_tokens: step.completion_tokens,
        total_tokens: step.prompt_tokens.saturating_add(step.completion_tokens),
        prompt_tokens_details: None,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        extra: IndexMap::new(),
    }
}

fn completion_event<'event>(
    step: &'event StepInput,
    usage: &'event Usage,
    wire: WireRequest<'event>,
) -> CompletionEvent<'event> {
    CompletionEvent {
        status_code: step.status_code,
        wire,
        body: &step.body,
        provider: &step.provider,
        stream: step.stream.0,
        prompt_cache_response_complete: step.complete_stream.0,
        cache_hit: CacheHit(step.cache_hit.0),
        completion_start_time: seconds(step.completion_millis),
        usage: Some(usage),
        router_model_id: step.router_model_id.as_deref(),
    }
}

fn route_stamp(input: &Input) -> Option<RouteStamp> {
    input.route.as_ref().map(|route| RouteStamp {
        router_name: route.router_name.clone(),
        baseline_model: route.baseline_model.clone(),
        baseline_deployment_id: route.baseline_deployment_id.clone(),
    })
}

fn selected(log: &BaselineLog) -> StepView {
    StepView {
        capture: log
            .context
            .as_ref()
            .map(|context| capture_view(&context.capture)),
        observation: None,
    }
}

fn finish_wire(input: &Input) -> Result<(HeaderMap, Url), String> {
    let deployment = route_deployment(input);
    let base = deployment
        .and_then(|entry| entry.api_base.as_deref())
        .unwrap_or(DEFAULT_BASE);
    let key = deployment
        .and_then(|entry| entry.api_key.as_deref())
        .unwrap_or_default();
    let mut headers = HeaderMap::new();
    headers.insert(
        "x-api-key",
        HeaderValue::from_str(key).map_err(|error| error.to_string())?,
    );
    let url = Url::parse(&format!("{base}{MESSAGES_PATH}")).map_err(|error| error.to_string())?;
    Ok((headers, url))
}

struct StepRunner<'run, C, R, T, S, M> {
    input: &'run Input,
    route: Option<RouteStamp>,
    clock: &'run ProbeClock,
    collector: &'run Collector<C, R, T, S, M>,
    log: BaselineLog,
}

impl<C, R, T, S, M> StepRunner<'_, C, R, T, S, M>
where
    C: Clock,
    R: BaselineRouter,
    T: TokenCounter,
    S: ThinkingCacheSupport,
    M: MinimumCacheTokens,
{
    async fn finish(&mut self, step: &StepInput) -> Result<StepView, String> {
        let (headers, url) = finish_wire(self.input)?;
        let wire = WireRequest {
            headers: &headers,
            url: &url,
        };
        let usage = usage_of(step);
        self.collector
            .finalize(&mut self.log, &completion_event(step, &usage, wire))
            .await;
        Ok(observed(&self.log))
    }

    async fn step(
        &mut self,
        step: &StepInput,
        resolution: &ResolutionContext<'_>,
    ) -> Result<StepView, String> {
        self.clock.set(seconds(step.now_millis));
        let request = pre_call_request(self.input, self.route.as_ref(), step);
        match step.kind {
            StepKind::Select => {
                self.log = BaselineLog::default();
                self.collector
                    .pre_call(&mut self.log, &request, resolution)
                    .await;
                Ok(selected(&self.log))
            }
            StepKind::Retry => {
                self.collector
                    .pre_call(&mut self.log, &request, resolution)
                    .await;
                Ok(observed(&self.log))
            }
            StepKind::Finish => self.finish(step).await,
            StepKind::Invalidate => {
                self.collector.invalidate(&mut self.log, &step.reason);
                Ok(observed(&self.log))
            }
        }
    }
}

pub(super) async fn run(input: &Input) -> Result<Output, String> {
    let tables = CatalogTables::new(Arc::new(CatalogStore::bundled()));
    let snapshot = tables.model_cost.load();
    let resolution = tables.context(&snapshot);
    let specs: Vec<DeploymentSpec> = input.deployments.iter().map(deployment_spec).collect();
    let clock = ProbeClock(Arc::new(Mutex::new(0.0_f64)));
    let collector = Collector::new(
        clock.clone(),
        ProbeRouter {
            deployments: &specs,
            entries: &input.catalog,
            resolution: &resolution,
        },
        ProbeCounter(AtomicUsize::new(0)),
        Thinking,
        Minimum(&input.catalog),
    );
    let mut runner = StepRunner {
        input,
        route: route_stamp(input),
        clock: &clock,
        collector: &collector,
        log: BaselineLog::default(),
    };
    let mut steps = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        steps.push(runner.step(step, &resolution).await?);
    }
    Ok(Output {
        baseline: resolve_baseline(input, &specs, &resolution).await?,
        steps,
    })
}
