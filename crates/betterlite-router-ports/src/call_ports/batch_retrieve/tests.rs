#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_router::cooldown_decisions::failure::{ErrorStatus, FailureClass, FailureFacts};
use betterlite_router::cooldown_policy::direct::SetCooldownFuture;
use betterlite_router::cooldown_policy::service::{CooldownAttempt, CooldownSource};
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::types::CandidateView as _;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::routing_value_store::Clock;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_batch_retrieve::{
    HealthyAnswer, HealthyDeploymentList as _, ModelDeploymentList as _,
};
use betterlite_sdk::router_generic::ports::GenericProviders as _;
use rstest::rstest;

use super::{BatchCatalog, HealthyListAdapter, ModelListAdapter, catalog_error, request_facts};
use crate::completion_ports::tests::support::{Services, lock, text, two_deployments};
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;
use crate::router_caches::RouterCaches;
use crate::router_caches::reads::{CacheServices, CooldownReads};
use crate::router_caches::scheduler::request_scheduler;
use crate::router_source::{NoRouter, RouterSource};

struct Live(Mutex<Option<Arc<ProxyRouter>>>);

impl RouterSource for Live {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        lock(&self.0).clone().ok_or(NoRouter)
    }
}

#[tokio::test]
async fn each_list_reads_current_router() {
    let live = Arc::new(Live(Mutex::new(None)));
    let source: Arc<dyn RouterSource> = Arc::<Live>::clone(&live);
    let list = ModelListAdapter {
        source: Arc::clone(&source),
    };
    let healthy = HealthyListAdapter {
        source,
        services: Arc::new(Services),
    };
    assert_eq!(
        list.model_list(None).unwrap_err().to_string(),
        NoRouter.to_string()
    );
    let request = RequestMap::new();
    let error = healthy
        .healthy_deployments(Some("chat"), &[], None, &request)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), NoRouter.to_string());
    *lock(&live.0) = Some(two_deployments());
    let rows = list.model_list(Some("chat")).unwrap();
    assert_eq!(rows.len(), 2);
    let restored = healthy
        .healthy_deployments(Some("chat"), &[], None, &request)
        .await
        .unwrap();
    assert!(list.model_list(Some("absent")).unwrap().is_empty());
    assert_eq!(
        list.provider(&rows[0].litellm_params).as_deref(),
        Some("openai")
    );
    assert_eq!(restored, HealthyAnswer::Many(rows));
}

#[tokio::test]
async fn named_deployment_and_pool() {
    let source: Arc<dyn RouterSource> = Arc::new(two_deployments());
    let rows = ModelListAdapter {
        source: Arc::clone(&source),
    }
    .model_list(None)
    .unwrap();
    let healthy = HealthyListAdapter {
        source,
        services: Arc::new(Services),
    };
    let request = RequestMap::new();
    let single = healthy
        .healthy_deployments(Some("dep-b"), &[], None, &request)
        .await
        .unwrap();
    assert_eq!(single, HealthyAnswer::One(Box::new(rows[1].clone())));
    let specific = healthy
        .healthy_deployments(Some("chat"), &[], Some(true), &request)
        .await
        .unwrap();
    assert_eq!(specific, HealthyAnswer::Many(Vec::new()));
    let error = healthy
        .healthy_deployments(Some("absent"), &[], None, &request)
        .await
        .unwrap_err();
    assert_eq!(class_status(&error.0.class), Some(400));
}

// Keep the cooldown service's nested futures out of the test coroutine's layout.
fn cool_first<'cache>(
    caches: &'cache RouterCaches,
    router: &ProxyRouter,
) -> SetCooldownFuture<'cache> {
    let failure = FailureFacts {
        class: FailureClass::RateLimit,
        status: ErrorStatus::Code(429),
        advisor_orchestration: false,
        background_response_cost_poll: false,
        wrapped_exception: None,
        caller_timeout: None,
    };
    let attempt = CooldownAttempt {
        deployment_id: "dep-a",
        failure: &failure,
        exception: "rate limited",
        header_retry_after: None,
        requested_model_group: None,
    };
    let snapshot = router.catalog_snapshot();
    Box::pin(
        caches.cooldowns.cool_deployment(
            &router
                .catalog_queries(&snapshot, &router.indexes_snapshot())
                .lookup,
            CooldownSource::Callback(&attempt),
        ),
    )
}

async fn cooled_services(router: &Arc<ProxyRouter>) -> CacheServices {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list: []\nrouter_settings:\n  cooldown_time: 30\n")
    .unwrap();
    let clock: Clock = Arc::new(|| 0.0_f64);
    let caches = RouterCaches::new(&config, None, Arc::clone(&clock)).unwrap();
    assert!(cool_first(&caches, router).await.unwrap());
    CacheServices {
        cooldowns: CooldownReads {
            service: caches.cooldowns,
        },
        source: Arc::new(Arc::clone(router)),
        scheduler: request_scheduler(&config, None, clock).unwrap(),
    }
}

#[tokio::test]
async fn only_healthy_list_filters_cooldowns() {
    let router = two_deployments();
    let services = Arc::new(cooled_services(&router).await);
    let source: Arc<dyn RouterSource> = Arc::new(router);
    let healthy = HealthyListAdapter {
        source: Arc::clone(&source),
        services,
    };
    let rows = ModelListAdapter { source }.model_list(None).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].model_name, "chat");
    assert_eq!(rows[1].model_name, "chat");
    assert_eq!(rows[0].litellm_params["model"], text("openai/gpt-4o"));
    assert_eq!(rows[1].litellm_params["model"], text("openai/gpt-4o-mini"));
    assert_eq!(rows[0].model_info["id"], text("dep-a"));
    assert_eq!(rows[1].model_info["id"], text("dep-b"));
    let answer = healthy
        .healthy_deployments(Some("chat"), &[], Some(false), &RequestMap::new())
        .await
        .unwrap();
    let expected = HealthyAnswer::Many(vec![rows[1].clone()]);
    assert_eq!(answer, expected);
    let all = healthy
        .healthy_deployments(None, &[], None, &RequestMap::new())
        .await
        .unwrap();
    assert_eq!(all, expected);
}

#[rstest]
#[case::alias("short", "first")]
#[case::group("priority", "first")]
#[case::fallback("missing", "last")]
#[tokio::test]
async fn catalog_resolves_groups(#[case] model: &str, #[case] id: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: chat
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: first}
  - model_name: backup
    litellm_params: {model: openai/gpt-4o-mini}
    model_info: {id: last}
router_settings:
  fallbacks:
    - '*': [backup]
  model_group_alias: {short: chat}
  routing_groups:
    - group_name: priority
      models: [chat]
      routing_strategy: simple-shuffle
",
    )
    .unwrap();
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let router = Arc::new(ProxyRouter::build(parts).unwrap());
    let source = Arc::new(router);
    let healthy = HealthyListAdapter {
        source,
        services: Arc::new(Services),
    };
    let answer = healthy
        .healthy_deployments(Some(model), &[], None, &RequestMap::new())
        .await
        .unwrap();
    let HealthyAnswer::Many(rows) = answer else {
        panic!("expected pool");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].model_info["id"], text(id));
}

#[test]
fn catalog_preserves_routing_failures() {
    let bad_model = CatalogLookupError::NoHealthyDeployments {
        model: String::from("unknown"),
    };
    let error = catalog_error(LookupError::Route(bad_model));
    assert_eq!(class_status(&error.class), Some(400));
    let bad_alias = LookupError::MalformedAlias {
        alias: String::from("fast"),
        field: "hidden",
    };
    let expected = bad_alias.to_string();
    assert_eq!(catalog_error(bad_alias).to_string(), expected);
}

#[test]
fn wildcard_provider_uses_router() {
    let router = two_deployments();
    let snapshot = router.catalog_snapshot();
    let view = BatchCatalog {
        indexes: &router.indexes_snapshot(),
        router: &router,
        snapshot: &snapshot,
    };
    assert_eq!(view.inferred_provider("gpt-4o").as_deref(), Some("openai"));
}

#[test]
fn carries_selection_inputs() {
    let request = serde_json::from_str(
        r#"{
        "input":"prompt","instructions":"summarize","system":"system text",
        "tools":["lookup"],"response_format":{},"allowed_model_region":"eu","_target_order":2
    }"#,
    )
    .unwrap();
    let messages = [text("retrieve")];
    let facts = request_facts(&messages, &request);
    assert_eq!(facts.messages, Some(Vec::from(messages)));
    assert_eq!(facts.input, Some(text("prompt")));
    assert_eq!(facts.instructions.as_deref(), Some("summarize"));
    assert_eq!(facts.system, Some(text("system text")));
    assert_eq!(facts.tools, [text("lookup")]);
    assert!(facts.response_format);
    assert_eq!(facts.allowed_model_region.as_deref(), Some("eu"));
    assert_eq!(facts.target_order, Some(2));
}
