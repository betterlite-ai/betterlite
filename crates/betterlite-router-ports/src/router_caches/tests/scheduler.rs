use std::time::Duration;

use betterlite_router::request_scheduler::flow::FlowItem;

use super::support::{clock, config, load};
use crate::router_caches::scheduler::request_scheduler;

#[test]
fn scheduler_uses_the_configured_polling_interval() {
    let loaded = load("model_list: []\nrouter_settings:\n  polling_interval: 0.5\n");
    let scheduler = request_scheduler(&loaded, None, clock()).expect("the scheduler builds");
    assert_eq!(scheduler.polling_interval(), Duration::from_millis(500));
}

#[tokio::test]
async fn scheduler_queues_a_request_without_a_shared_store() {
    let loaded = config();
    let scheduler = request_scheduler(&loaded, None, clock()).expect("the scheduler builds");
    scheduler
        .add_request(&FlowItem {
            priority: 0,
            request_id: "local".to_owned(),
            model: "gpt-4o".to_owned(),
        })
        .await
        .expect("the request queues");
    let queued = scheduler.queue("gpt-4o").await.expect("the queue reads");
    assert_eq!(queued.warning, None);
    assert_eq!(queued.value.len(), 1);
}

// str(uuid.uuid4()) is the hyphenated 36-character form
#[test]
fn request_ids_are_uuids() {
    let loaded = config();
    let scheduler = request_scheduler(&loaded, None, clock()).expect("the scheduler builds");
    let generated = scheduler
        .next_request_id()
        .expect("the id generator answers");
    assert_eq!(generated.len(), 36);
    assert_eq!(generated.matches('-').count(), 4);
}
