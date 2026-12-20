use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use betterlite_anthropic::cache_prediction_targets::target::WireRequest;
use betterlite_core::routes::CallType;
use betterlite_models::baseline_history::usage::Usage;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::routing_baselines::collector::{
    BaselineLog, Collector, CompletionEvent, PreCallRequest, RouteStamp,
};
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use url::Url;

use super::baseline::resolve_baseline;
use super::fake::{Minimum, ProbeClock, ProbeCounter, ProbeRouter, Thinking};
use super::wire::{
    DeploymentInput, Input, Output, RouteInput, StepInput, StepKind, StepView, capture_view,
    observed, seconds,
};

const MESSAGES_PATH: &str = "/v1/messages";
const DEFAULT_BASE: &str = "https://api.anthropic.com";

fn deployment_spec(deployment: &DeploymentInput) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), Json::Text(deployment.model.clone()));
    for (name, value) in [
        ("api_key", &deployment.api_key),
        ("api_base", &deployment.api_base),
        ("custom_llm_provider", &deployment.custom_llm_provider),
        ("base_model", &deployment.base_model),
    ] {
        if let Some(value) = value {
            params.insert(name.to_owned(), Json::Text(value.clone()));
        }
    }
    let mut info = JsonObject::new();
    for (name, value) in [
        ("id", &deployment.id),
        ("base_model", &deployment.info_base_model),
    ] {
        if let Some(value) = value {
            info.insert(name.to_owned(), Json::Text(value.clone()));
        }
    }
    DeploymentSpec {
        model_name: deployment.model_name.clone(),
        litellm_params: params,
        model_info: info,
        extra: JsonObject::new(),
    }
}

fn route_deployment<'input>(input: &'input Input) -> Option<&'input DeploymentInput> {
    let route: &RouteInput = input.route.as_ref()?;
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
        stream: step.stream,
        prompt_cache_response_complete: step.complete_stream,
        cache_hit: step.cache_hit,
        completion_start_time: seconds(step.completion_millis),
        usage: Some(usage),
        router_model_id: step.router_model_id.as_deref(),
    }
}

pub(super) async fn run(input: &Input) -> Result<Output, String> {
    let bundled: Arc<ModelCatalog> = BundledCatalog::default().get();
    let empty: BTreeSet<String> = BTreeSet::new();
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let resolution = ResolutionContext {
        catalog: bundled.as_ref(),
        known_model_names: &empty,
        custom_providers: &empty,
        environment: &environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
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
    let route = input.route.as_ref().map(|route| RouteStamp {
        router_name: route.router_name.clone(),
        baseline_model: route.baseline_model.clone(),
        baseline_deployment_id: route.baseline_deployment_id.clone(),
    });
    let mut log = BaselineLog::default();
    let mut steps = Vec::with_capacity(input.steps.len());
    for step in &input.steps {
        clock.set(seconds(step.now_millis));
        let request = pre_call_request(input, route.as_ref(), step);
        match step.kind {
            StepKind::Select => {
                log = BaselineLog::default();
                collector.pre_call(&mut log, &request, &resolution).await;
                steps.push(StepView {
                    capture: log
                        .context
                        .as_ref()
                        .map(|context| capture_view(&context.capture)),
                    observation: None,
                });
            }
            StepKind::Retry => {
                collector.pre_call(&mut log, &request, &resolution).await;
                steps.push(observed(&log));
            }
            StepKind::Finish => {
                let deployment = route_deployment(input);
                let base = deployment
                    .and_then(|entry| entry.api_base.as_deref())
                    .unwrap_or(DEFAULT_BASE);
                let key = deployment
                    .and_then(|entry| entry.api_key.as_deref())
                    .unwrap_or_default();
                let mut headers = HeaderMap::new();
                let header = HeaderValue::from_str(key).map_err(|error| error.to_string())?;
                headers.insert("x-api-key", header);
                let url = Url::parse(&format!("{base}{MESSAGES_PATH}"))
                    .map_err(|error| error.to_string())?;
                let wire = WireRequest {
                    headers: &headers,
                    url: &url,
                };
                let usage = usage_of(step);
                collector
                    .finalize(&mut log, &completion_event(step, &usage, wire))
                    .await;
                steps.push(observed(&log));
            }
            StepKind::Invalidate => {
                collector.invalidate(&mut log, &step.reason);
                steps.push(observed(&log));
            }
        }
    }
    Ok(Output {
        baseline: resolve_baseline(input, &specs, &resolution).await?,
        steps,
    })
}
