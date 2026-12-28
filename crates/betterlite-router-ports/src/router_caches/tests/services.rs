use std::ptr::{addr_eq, from_ref};
use std::sync::Arc;

use betterlite_router::request_scheduler::flow::FlowItem;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::services::RouteServices as _;

use super::support::{caches, clock, config, cool_rate_limited, router};
use crate::proxy_router::router::ProxyRouter;
use crate::router_caches::reads::{CacheServices, CooldownReads};
use crate::router_caches::scheduler::request_scheduler;
use crate::router_source::{NoRouter, RouterSource};

struct NoSource;

impl RouterSource for NoSource {
    fn current(&self) -> Result<Arc<ProxyRouter>, NoRouter> {
        Err(NoRouter)
    }
}

fn ids() -> Vec<String> {
    vec![String::from("dep-1"), String::from("dep-2")]
}

async fn assert_services_queue_the_request(
    services: &CacheServices,
    scheduler: &Arc<RequestScheduler>,
) {
    let held = services
        .request_scheduler()
        .expect("the queue is configured");
    assert!(addr_eq(from_ref(held), Arc::as_ptr(scheduler)));
    scheduler
        .add_request(&FlowItem {
            priority: 0,
            request_id: "local".to_owned(),
            model: "gpt-4o".to_owned(),
        })
        .await
        .expect("the request queues");
    let queued = held.queue("gpt-4o").await.expect("the queue reads");
    assert_eq!(queued.warning, None);
    assert_eq!(queued.value.len(), 1);
}

#[tokio::test]
async fn services_the_cache_reads_name_the_cooled_deployment() {
    let loaded = config();
    let fixture_router = router(&loaded);
    let built = caches(&loaded);
    assert!(
        cool_rate_limited(&built, &fixture_router)
            .await
            .expect("the cooldown call completes")
    );
    let scheduler = request_scheduler(&loaded, None, clock()).expect("the scheduler builds");
    let services = CacheServices {
        cooldowns: CooldownReads {
            service: Arc::clone(&built.cooldowns),
        },
        source: Arc::new(Arc::clone(&fixture_router)),
        scheduler: Arc::clone(&scheduler),
    };
    let model_ids = ids();
    assert_eq!(
        services.cooling_deployments(&model_ids).await,
        vec![String::from("dep-1")]
    );
    assert_eq!(services.cooldown_list(), vec![String::from("dep-1")]);
    assert_eq!(
        services.min_cooldown(&model_ids).to_bits(),
        30.0_f64.to_bits()
    );
    assert_services_queue_the_request(&services, &scheduler).await;
    assert!(services.deployment_affinity().is_none());
    assert!(services.prompt_affinity().is_none());
    assert!(services.model_rate_limits().is_none());
    assert!(services.model_generalizations().is_none());
    assert!(services.least_busy().is_none());
    assert!(services.routing_group("g").is_none());
    assert!(services.routing_plugins().is_empty());
}

#[test]
fn services_a_source_without_a_router_answers_an_empty_cooldown_list() {
    let loaded = config();
    let built = caches(&loaded);
    let services = CacheServices {
        cooldowns: CooldownReads {
            service: Arc::clone(&built.cooldowns),
        },
        source: Arc::new(NoSource),
        scheduler: request_scheduler(&loaded, None, clock()).expect("the scheduler builds"),
    };
    assert!(services.cooldown_list().is_empty());
}
