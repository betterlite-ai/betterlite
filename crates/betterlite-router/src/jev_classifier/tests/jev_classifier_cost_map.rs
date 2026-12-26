#![cfg(test)]

use std::str::FromStr as _;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use rust_decimal::Decimal;

use super::super::service::{JevClassifierService, JevServiceDeps};
use super::jev_classifier_behaviors::{Reply, ScriptedTransport, classified, deciding_http};
use super::{
    PROMPT, catalog, clock_fn, model_cost, priced_catalog, request, scorer, snapshot, verdict_body,
};

fn priced_reply() -> Reply {
    Reply::Http {
        status: 200,
        body: verdict_body(
            "SIMPLE",
            0.75_f64,
            &[("SIMPLE", 0.75_f64)],
            None,
            Some((1_000_000, 2_000_000)),
        ),
    }
}

// the classifier prices its own call from the map loaded at each verdict, so a reload's new price reaches the next one
#[tokio::test]
async fn the_classifier_cost_follows_a_swapped_cost_map() {
    let store = model_cost(catalog());
    let transport = Arc::new(ScriptedTransport::new(vec![priced_reply(), priced_reply()]));
    let classifier = JevClassifierService::new(
        deciding_http(&["SIMPLE", "MEDIUM", "COMPLEX", "REASONING"]),
        JevServiceDeps {
            transport,
            scorer: scorer(),
            model_cost: Arc::clone(&store),
            observer: None,
            clock: clock_fn(Arc::new(AtomicU64::new(0))),
        },
    );
    let before = classifier
        .classify(&request(PROMPT, None, None))
        .await
        .unwrap();
    assert_eq!(
        classified(&before.outcome).classifier_cost,
        Some(Decimal::from_str("0.042").unwrap())
    );
    store.store(snapshot(priced_catalog("0.000000084")));
    let after = classifier
        .classify(&request(PROMPT, None, None))
        .await
        .unwrap();
    assert_eq!(
        classified(&after.outcome).classifier_cost,
        Some(Decimal::from_str("0.084").unwrap())
    );
}
