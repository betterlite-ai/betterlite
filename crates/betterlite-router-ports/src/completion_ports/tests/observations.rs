use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::params::{ParamSupport, ResolvedProvider};
use betterlite_sdk::call_wrapper::ports::WrapperClock as _;
use betterlite_sdk::router_completion::ports::{ReasoningSteps as _, RouterMetrics as _};
use betterlite_sdk::router_completion::types::RouterService;
use rstest::rstest;

use super::first_deployment;
use super::support::{Clock, Counters, chat_request, lock, text, two_deployments};
use crate::completion_ports::metrics::MetricsAdapter;
use crate::completion_ports::reasoning::ReasoningAdapter;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};

#[derive(Default)]
struct Live {
    router: Mutex<Option<Arc<ProxyRouter>>>,
    reads: AtomicUsize,
}

impl RouterSource for Live {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        lock(&self.router).clone().ok_or(NoRouter)
    }
}

#[test]
fn metrics_follow_the_live_router() {
    let live = Arc::new(Live::default());
    let counters = Arc::new(Counters::default());
    let metrics = MetricsAdapter {
        source: Arc::<Live>::clone(&live),
        counters: Arc::<Counters>::clone(&counters),
    };
    let router = two_deployments();
    let deployment = first_deployment(&router);
    metrics.track_deployment(&deployment);
    assert!(lock(&counters.0).is_empty());
    *lock(&live.router) = Some(router);
    metrics.track_deployment(&deployment);
    metrics.service_success(RouterService::ACompletion, Clock.now(), Clock.now());
    assert_eq!(live.reads.load(Ordering::SeqCst), 3);
    assert_eq!(*lock(&counters.0), ["dep-a"]);
}

struct Support {
    authenticating: bool,
    params: Vec<String>,
}

impl ParamSupport for Support {
    fn is_authenticating_provider(&self, _model: &str, _provider: Option<&str>) -> bool {
        self.authenticating
    }

    fn resolve_provider(&self, model: &str, _provider: Option<&str>) -> Option<ResolvedProvider> {
        Some(ResolvedProvider {
            model: model.to_owned(),
            custom_llm_provider: String::from("openai"),
        })
    }

    fn supported_openai_params(
        &self,
        _model: &str,
        _provider: &str,
        _base_model: Option<&str>,
    ) -> Option<Vec<String>> {
        Some(self.params.clone())
    }
}

#[rstest]
#[case::unsupported(false, Vec::new(), None)]
#[case::supported(false, vec![String::from("reasoning_effort")], Some(text("high")))]
#[case::authenticating(true, Vec::new(), Some(text("high")))]
fn classifier_effort(
    #[case] authenticating: bool,
    #[case] params: Vec<String>,
    #[case] expected: Option<Json>,
) {
    let router = two_deployments();
    let mut deployment = first_deployment(&router);
    deployment
        .litellm_params
        .insert(String::from("thinking"), Json::Bool(true));
    let adapter = ReasoningAdapter {
        source: Arc::new(router),
        params: Arc::new(Support {
            authenticating,
            params,
        }),
    };
    let mut request = chat_request("chat");
    request.insert(String::from("reasoning_effort"), text("high"));
    let metadata =
        serde_json::from_str(r#"{"internal_call_origin":"autorouter_classifier"}"#).unwrap();
    request.insert(String::from("metadata"), metadata);
    adapter.drop_effort(&deployment, "chat", &mut request);
    assert_eq!(request.get("reasoning_effort"), expected.as_ref());
    let effective = adapter.params(&deployment, &request);
    assert_eq!(effective.contains_key("thinking"), expected.is_none());
    assert_eq!(
        deployment.litellm_params.get("thinking"),
        Some(&Json::Bool(true))
    );
}
