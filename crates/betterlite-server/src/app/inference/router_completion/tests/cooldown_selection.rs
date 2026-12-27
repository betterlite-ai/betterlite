use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_decisions::failure::{
    ErrorStatus, FailureClass, FailureFacts, Seconds,
};
use betterlite_router::cooldown_policy::service::{CooldownCall, CooldownSource};
use betterlite_router::router_core::services::DEFAULT_MIN_COOLDOWN;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::{FallbackRun, NoDeploymentFacts, Selection};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks as _};

use super::{chat_request, environment, install_router, routing_adapter, server_state};
use crate::app::inference::router_completion::inputs::Inputs;
use crate::app::inference::router_completion::{proxy_seam, router_completion};
use crate::routing::router_core::startup::startup_services;
use crate::state::ServerState;

fn fixture_answer() -> Serving {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        super::ANSWER_JSON,
    );
    serve(answer, Duration::ZERO).unwrap()
}

// second_weight is a whole yaml line: with dep-two weighted and dep-one not, an unfiltered shuffle always picks dep-two
fn two_groups(
    id_suffix: &str,
    first_base: &str,
    second_base: &str,
    other_base: &str,
    second_weight: &str,
) -> String {
    format!(
        "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one-{id_suffix}\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: {first_base}\n      api_key: deployment-key\n  - model_name: chat\n    model_info:\n      id: dep-two-{id_suffix}\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: {second_base}\n      api_key: deployment-key\n{second_weight}  - model_name: other\n    model_info:\n      id: dep-other-{id_suffix}\n    litellm_params:\n      model: openai/gpt-4.1\n      api_base: {other_base}\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  allowed_fails: 0\n"
    )
}

fn cooldown_state(source: &str) -> Arc<ServerState> {
    let mut raw = server_state(source, &environment());
    // Router assembly can outlast the shortest cooldown on a busy runner.
    let caches = RouterCaches::new(&raw.config, None, Arc::new(|| 0.0_f64)).unwrap();
    let runtime = raw.token_limits.as_mut().unwrap();
    runtime.local = caches.local;
    runtime.counters = caches.counters;
    runtime.cooldowns = caches.cooldowns;
    let state = Arc::new(raw);
    assert!(install_router(&state, false));
    state
}

fn unreachable_groups(id_suffix: &str, second_weight: &str) -> Arc<ServerState> {
    let base = "http://127.0.0.1:1/v1";
    let source = two_groups(id_suffix, base, base, base, second_weight);
    cooldown_state(&source)
}

pub(crate) async fn cool(state: &Arc<ServerState>, deployment_id: &str, seconds: f64) {
    let runtime = state.token_limits.as_ref().unwrap();
    let failure = FailureFacts {
        class: FailureClass::RateLimit,
        status: ErrorStatus::Code(429),
        advisor_orchestration: false,
        background_response_cost_poll: false,
        wrapped_exception: None,
        caller_timeout: None,
    };
    let call = CooldownCall {
        deployment_id,
        failure: &failure,
        exception: "rate limited",
        time_to_cooldown: Some(Seconds(seconds)),
        requested_model_group: None,
    };
    let cooling = {
        let router = state.shared.router.get().unwrap();
        let snapshot = router.catalog_snapshot();
        let indexes = router.indexes_snapshot();
        let lookup = router.catalog_queries(&snapshot, &indexes).lookup;
        runtime
            .cooldowns
            .cool_deployment(&lookup, CooldownSource::Direct(&call))
    };
    assert!(cooling.await.unwrap());
}

async fn picked_ids(state: &Arc<ServerState>, picks: usize) -> Vec<String> {
    let adapter = routing_adapter(state);
    let request = chat_request();
    let messages = request.get("messages").cloned().unwrap();
    let mut ids = Vec::new();
    for _pick in 0..picks {
        let selection = Selection("chat", &messages, None, &request, None, None);
        let deployment = adapter.select(&selection).await.unwrap();
        let Some(Json::Text(id)) = deployment.model_info.get("id") else {
            panic!("the picked deployment has no id");
        };
        ids.push(id.clone());
    }
    ids
}

#[tokio::test]
async fn cooldown_keeps_a_cooled_deployment_out_of_every_pick() {
    let state = unreachable_groups("cooled", "      weight: 1\n");
    cool(&state, "dep-two-cooled", 9.0_f64).await;
    let ids = picked_ids(&state, 20).await;
    assert_eq!(ids, vec![String::from("dep-one-cooled"); 20]);
}

#[tokio::test]
async fn cooldown_of_another_group_leaves_the_pick_alone() {
    let state = unreachable_groups("other-group", "");
    cool(&state, "dep-other-other-group", 9.0_f64).await;
    let ids = picked_ids(&state, 60).await;
    assert!(ids.contains(&String::from("dep-one-other-group")));
    assert!(ids.contains(&String::from("dep-two-other-group")));
}

#[tokio::test]
async fn cooldown_of_the_whole_group_answers_the_no_deployment_error_without_a_request() {
    let first = fixture_answer();
    let second = fixture_answer();
    let source = two_groups(
        "all-cooled",
        &format!("http://{}/v1", first.address),
        &format!("http://{}/v1", second.address),
        "http://127.0.0.1:1/v1",
        "",
    );
    let state = cooldown_state(&source);
    cool(&state, "dep-one-all-cooled", 3.0_f64).await;
    cool(&state, "dep-two-all-cooled", 9.0_f64).await;
    let completion = router_completion(&state).unwrap().completion;
    let Err(error) = completion.acompletion(chat_request(), None, None).await else {
        panic!("a group with every deployment cooling answered");
    };
    assert!(
        error
            .to_string()
            .contains("All deployments for selected model are in cooldown."),
        "{error}"
    );
    assert_eq!(
        error.no_deployment,
        Some(Box::new(NoDeploymentFacts {
            error_type: String::from("all_deployments_in_cooldown"),
            cooldown_time: 3.0_f64,
        }))
    );
    assert!(matches!(first.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(second.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn cooldown_reads_exist_only_with_the_routing_runtime() {
    let state = unreachable_groups("runtime-check", "");
    cool(&state, "dep-one-runtime-check", 3.0_f64).await;
    let ids = vec![
        String::from("dep-one-runtime-check"),
        String::from("dep-two-runtime-check"),
    ];
    let services = Inputs::load(&state, &proxy_seam(&state).unwrap())
        .unwrap()
        .services;
    assert_eq!(
        services.cooling_deployments(&ids).await,
        vec![String::from("dep-one-runtime-check")]
    );
    assert_eq!(services.min_cooldown(&ids).to_bits(), 3.0_f64.to_bits());
    let mut raw_state = server_state(
        &two_groups(
            "no-runtime",
            "http://127.0.0.1:1/v1",
            "http://127.0.0.1:1/v1",
            "http://127.0.0.1:1/v1",
            "",
        ),
        &environment(),
    );
    raw_state.token_limits = None;
    let bare = Arc::new(raw_state);
    let bare_services = Inputs::load(&bare, &proxy_seam(&bare).unwrap())
        .unwrap()
        .services;
    assert!(bare_services.cooling_deployments(&ids).await.is_empty());
    assert_eq!(
        bare_services.min_cooldown(&ids).to_bits(),
        DEFAULT_MIN_COOLDOWN.to_bits()
    );
}

struct Down(AtomicUsize);

#[async_trait]
impl GenericAttempt for Down {
    async fn call(&self, _request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        let class = ErrorClass::InternalServer(Box::new(ErrorContext {
            message: String::from("first deployment failed"),
            model: Some(String::from("chat")),
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        }));
        let mut error = GenericError::from(class);
        if let GenericError::Failed(failure) = &mut error {
            failure.failed_deployment_id = Some(String::from("dep-one-weighted"));
        }
        Err(error)
    }
}

#[tokio::test]
async fn indexes_generic_weighted_walk_skips_the_only_cooling_alternative() {
    let base = "http://127.0.0.1:1/v1";
    let groups = two_groups("weighted", base, base, base, "");
    let state = cooldown_state(&format!(
        "{groups}  enable_weighted_failover: true\n  num_retries: 0\n"
    ));
    let seam = proxy_seam(&state).unwrap();
    let inputs = Inputs::load(&state, &seam).unwrap();
    let mut config = inputs.fallbacks_config(&state, seam.config);
    config.services =
        Arc::new(startup_services(&state, seam.config, seam.runtime, &seam.cache).unwrap());
    let walk = GenericFallbacksAdapter {
        source: seam.router,
        config: Arc::new(config),
    };
    let run = || {
        Box::new(FallbackRun {
            request: chat_request(),
            fallbacks: Json::Null,
            context_window_fallbacks: Json::Null,
            content_policy_fallbacks: Json::Null,
            include_fallback_errors: false,
            caller: None,
        })
    };
    let calls = Arc::new(Down(AtomicUsize::new(0)));
    let attempt: Arc<dyn GenericAttempt> = Arc::<Down>::clone(&calls);
    assert!(walk.run(run(), Arc::clone(&attempt)).await.is_err());
    assert_eq!(calls.0.swap(0, Ordering::Relaxed), 2);
    cool(&state, "dep-two-weighted", 30.0_f64).await;
    assert!(walk.run(run(), attempt).await.is_err());
    assert_eq!(calls.0.load(Ordering::Relaxed), 1);
}
