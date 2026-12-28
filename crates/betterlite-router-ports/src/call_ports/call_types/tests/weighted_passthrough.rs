#![cfg(test)]

use std::future::ready;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::router_core::services::{CoolingDeploymentsFuture, RouteServices};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::Executor;
use betterlite_sdk::router_completion::ports::{CallCompaction, Compaction};
use betterlite_sdk::router_completion::types::{Deployment, RouterError};
use betterlite_sdk::router_generic::RouterGeneric;
use rstest::rstest;

use super::{RetryTool, services};
use crate::call_ports::fallbacks::GenericFallbacksAdapter;
use crate::completion_ports::routing::RoutingAdapter;
use crate::completion_ports::tests::applied::install_applied;
use crate::completion_ports::tests::support::{
    Cooldowns, cooled_walk, entry, parts, routing_config, text,
};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

async fn run_generic(
    generic: &RouterGeneric,
    recorder: &Arc<RetryTool>,
    args: RequestMap,
) -> Result<GenericOutcome, GenericError> {
    let executor: Executor = Arc::<RetryTool>::clone(recorder);
    let request = GenericRequest {
        call_type: String::from("acreate_container"),
        args,
        logging: None,
        caller: None,
    };
    generic
        .generic_call_with_fallbacks(executor, None, request)
        .await
}

type SelectionAttempts = Arc<Mutex<Vec<(String, Option<Json>)>>>;

#[derive(Default)]
struct SelectionLog {
    attempts: SelectionAttempts,
}

impl Compaction for SelectionLog {
    fn begin(&self, _surface: &str) -> Arc<dyn CallCompaction> {
        Arc::new(Self {
            attempts: Arc::clone(&self.attempts),
        })
    }
}

#[async_trait]
impl CallCompaction for SelectionLog {
    async fn arm(
        &self,
        group: &str,
        request: &RequestMap,
        _messages: &Json,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> Result<(), RouterError> {
        let exclusions = request.get("_excluded_deployment_ids").cloned();
        self.attempts
            .lock()
            .unwrap()
            .push((group.to_owned(), exclusions));
        Ok(())
    }

    fn pending(&self, _request: &RequestMap) -> bool {
        false
    }

    async fn compact(
        &self,
        _deployment: &Deployment,
        request: RequestMap,
    ) -> Result<RequestMap, RouterError> {
        Ok(request)
    }
}

fn blocked_alternative(selections: &Arc<SelectionLog>) -> RouterGeneric {
    let mut blocked = entry("chat", "dep-b", "openai/gpt-4o-mini");
    blocked
        .model_info
        .insert("blocked".to_owned(), Json::Bool(true));
    let entries = vec![entry("chat", "dep-a", "openai/gpt-4o"), blocked];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    install_applied(
        &router,
        &[("enable_weighted_failover", "true"), ("num_retries", "0")],
    );
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let mut ports = services(router, &source);
    Arc::get_mut(&mut ports.completion.parts)
        .unwrap()
        .compaction = Arc::<SelectionLog>::clone(selections);
    RouterGeneric::new(ports, Vec::new()).unwrap()
}

#[rstest]
#[case::passthrough(true)]
#[case::disabled(false)]
#[tokio::test]
async fn applied_flags_weighted_passthrough_consumes_exclusions(#[case] passthrough: bool) {
    let selections = Arc::new(SelectionLog::default());
    let generic = blocked_alternative(&selections);
    let recorder = Arc::new(RetryTool::default());
    let args = RequestMap::from([
        (String::from("model"), text("chat")),
        (
            String::from("passthrough_on_no_deployment"),
            Json::Bool(passthrough),
        ),
    ]);
    let result = run_generic(&generic, &recorder, args).await;
    let attempts = selections.attempts.lock().unwrap();
    assert_eq!(
        attempts.as_slice(),
        [
            (String::from("chat"), None),
            (String::from("chat"), Some(Json::List(vec![text("dep-a")]))),
        ]
    );
    let calls = recorder.0.lock().unwrap();
    if !passthrough {
        assert_primary_failure(result, &calls);
        return;
    }
    result.unwrap();
    let [first, retry] = calls.as_slice() else {
        panic!("expected the selected attempt and the passthrough retry");
    };
    assert_eq!(first.args.get("model"), Some(&text("openai/gpt-4o")));
    assert_eq!(retry.args.get("model"), Some(&text("chat")));
    assert!(!retry.args.contains_key("_excluded_deployment_ids"));
}

fn assert_primary_failure(result: Result<GenericOutcome, GenericError>, calls: &[GenericRequest]) {
    let Err(GenericError::Failed(failure)) = result else {
        panic!("expected the original provider failure");
    };
    assert_eq!(failure.failed_deployment_id.as_deref(), Some("dep-a"));
    let FailureCause::Class(ErrorClass::InternalServer(details)) = failure.cause else {
        panic!("expected an internal server error from dep-a");
    };
    assert_eq!(details.message, "the deployment is down");
    let [first] = calls else {
        panic!("expected one provider call and no passthrough call");
    };
    assert_eq!(first.args.get("model"), Some(&text("openai/gpt-4o")));
}

struct CoolingAfterFailure {
    recorder: Arc<RetryTool>,
}

impl RouteServices for CoolingAfterFailure {
    fn cooling_deployments<'read>(
        &'read self,
        ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        let failed = !self.recorder.0.lock().unwrap().is_empty();
        let cooling = ids
            .iter()
            .filter(|id| failed && id.as_str() == "dep-west")
            .cloned()
            .collect();
        Box::pin(ready(cooling))
    }
}

fn tagged(deployment: &str, model: &str, tag: &str) -> ModelEntry {
    let mut candidate = entry("chat", deployment, model);
    candidate
        .litellm_params
        .insert(String::from("tags"), Json::List(vec![text(tag)]));
    candidate
}

fn cooled_generic(router: Arc<ProxyRouter>, recorder: &Arc<RetryTool>) -> RouterGeneric {
    let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
    let mut ports = services(Arc::clone(&router), &source);
    let cooling: Arc<dyn RouteServices> = Arc::new(CoolingAfterFailure {
        recorder: Arc::clone(recorder),
    });
    let walk = cooled_walk(router, Arc::clone(&cooling));
    ports.fallbacks = Arc::new(GenericFallbacksAdapter {
        source: walk.source,
        config: walk.config,
    });
    let mut routing = routing_config(Vec::new(), Arc::new(Cooldowns::default()));
    routing.services = cooling;
    Arc::get_mut(&mut ports.completion.parts).unwrap().routing = Arc::new(RoutingAdapter {
        source,
        config: Arc::new(routing),
    });
    RouterGeneric::new(ports, Vec::new()).unwrap()
}

#[tokio::test]
async fn applied_flags_weighted_passthrough_keeps_exclusions_on_tag_error() {
    let entries = vec![
        tagged("dep-west", "openai/gpt-4o", "west"),
        tagged("dep-east", "openai/gpt-4o-mini", "east"),
    ];
    let router = Arc::new(ProxyRouter::build(parts(entries)).unwrap());
    install_applied(
        &router,
        &[
            ("enable_weighted_failover", "true"),
            ("enable_tag_filtering", "true"),
            ("num_retries", "0"),
        ],
    );
    let recorder = Arc::new(RetryTool::default());
    let generic = cooled_generic(router, &recorder);
    let args = serde_json::from_str(
        r#"{"model":"chat","litellm_metadata":{"tags":["west"]},"passthrough_on_no_deployment":true}"#,
    )
    .unwrap();
    run_generic(&generic, &recorder, args).await.unwrap();
    let calls = recorder.0.lock().unwrap();
    let [first, retry] = calls.as_slice() else {
        panic!("expected the selected attempt and the passthrough retry");
    };
    assert_eq!(first.args.get("model"), Some(&text("openai/gpt-4o")));
    assert_eq!(retry.args.get("model"), Some(&text("chat")));
    let exclusions = Json::List(vec![text("dep-west")]);
    assert_eq!(
        retry.args.get("_excluded_deployment_ids"),
        Some(&exclusions)
    );
}
