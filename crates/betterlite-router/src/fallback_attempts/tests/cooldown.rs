use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;

use super::{
    Accesses, Call, Events, GROUP, Harness, Services, Step, group, integer, name, observing,
    one_hop, request, script, text,
};
use crate::fallback_attempts::cooldown::FallbackCooldown;
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_observations::observer::FallbackOutcome;
use crate::router_predicates::JsonMap;

// one trigger call: the hop it saw, the deployment its error names and the events logged before it
#[derive(Debug, PartialEq, Eq)]
struct Cooled {
    model: String,
    depth: i64,
    deployment: Option<String>,
    events: usize,
}

struct Recording {
    events: Arc<Events>,
    cooled: Mutex<Vec<Cooled>>,
}

#[async_trait]
impl FallbackCooldown for Recording {
    async fn failed_target(&self, request: &JsonMap, error: &FallbackError) {
        let deployment = match error {
            FallbackError::Provider(failure) => failure.deployment_id.clone(),
            FallbackError::Routing(_)
            | FallbackError::Timeout(_)
            | FallbackError::Backoff { .. }
            | FallbackError::InvalidField { .. }
            | FallbackError::Unsupported { .. } => None,
        };
        let events = self.events.seen.lock().unwrap().len();
        self.cooled.lock().unwrap().push(Cooled {
            model: text(request, "model").unwrap(),
            depth: integer(request, "fallback_depth").unwrap(),
            deployment,
            events,
        });
    }
}

#[tokio::test(start_paused = true)]
async fn failed_target_is_cooled_after_its_failure_event() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::failed("backup")]);
    let (events, observers) = observing();
    let recording = Recording {
        events,
        cooled: Mutex::new(Vec::new()),
    };
    let services = Services {
        access: None,
        budget: None,
        caller: None,
        observers: &observers,
        cooldown: Some(&recording),
    };
    let mut request = request(GROUP);
    let error = one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap_err();
    let FallbackError::Provider(failure) = error else {
        panic!("the walk raises the target's provider error");
    };
    assert_eq!(failure.deployment_id.as_deref(), Some("backup-deployment"));
    // the group's own failure is the failure callback's to cool, so only the fallback target reaches the trigger
    assert_eq!(
        recording.cooled.lock().unwrap().as_slice(),
        [Cooled {
            model: String::from("backup"),
            depth: 1_i64,
            deployment: Some(String::from("backup-deployment")),
            events: 1_usize,
        }]
    );
}

#[tokio::test(start_paused = true)]
async fn nested_walk_cools_each_level_with_the_error_it_caught() {
    let harness = Harness::new(vec![group(GROUP, vec![name("a"), name("b")])], 5_i64, 0_i64);
    let mut source = script(vec![
        Step::failed("group"),
        Step::failed("a"),
        Step::failed("b"),
    ]);
    let (events, observers) = observing();
    let recording = Recording {
        events,
        cooled: Mutex::new(Vec::new()),
    };
    let services = Services {
        access: None,
        budget: None,
        caller: None,
        observers: &observers,
        cooldown: Some(&recording),
    };
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap_err();
    // a's own walk reaches b and raises b's error, which the outer level's except arm catches for a's hop
    assert_eq!(
        recording.cooled.lock().unwrap().as_slice(),
        [
            Cooled {
                model: String::from("b"),
                depth: 2_i64,
                deployment: Some(String::from("b-deployment")),
                events: 1_usize,
            },
            Cooled {
                model: String::from("a"),
                depth: 1_i64,
                deployment: Some(String::from("b-deployment")),
                events: 2_usize,
            },
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn answering_target_is_not_cooled() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::ok()]);
    let (events, observers) = observing();
    let recording = Recording {
        events,
        cooled: Mutex::new(Vec::new()),
    };
    let services = Services {
        access: None,
        budget: None,
        caller: None,
        observers: &observers,
        cooldown: Some(&recording),
    };
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(
        recording.events.seen.lock().unwrap().as_slice(),
        [(FallbackOutcome::Success, String::from(GROUP))]
    );
    assert!(recording.cooled.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn skipped_target_is_not_cooled() {
    let harness = Harness::new(
        vec![group(GROUP, vec![name("denied"), name("allowed")])],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![Step::failed("group"), Step::failed("allowed")]);
    let access = Accesses {
        denied: vec![String::from("denied")],
        allowed: Mutex::new(Vec::new()),
    };
    let (events, observers) = observing();
    let recording = Recording {
        events,
        cooled: Mutex::new(Vec::new()),
    };
    let services = Services {
        access: Some(&access),
        budget: None,
        caller: None,
        observers: &observers,
        cooldown: Some(&recording),
    };
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap_err();
    assert_eq!(source.script.calls.len(), 2_usize);
    assert_eq!(
        recording.cooled.lock().unwrap().as_slice(),
        [Cooled {
            model: String::from("allowed"),
            depth: 1_i64,
            deployment: Some(String::from("allowed-deployment")),
            events: 1_usize,
        }]
    );
}

type Walked = (Vec<Call>, Vec<(FallbackOutcome, String)>, ErrorClass);

// one failing walk over a two-target chain, with or without the trigger
async fn failing_walk(cooldown: Option<&dyn FallbackCooldown>) -> Walked {
    let harness = Harness::new(vec![group(GROUP, vec![name("a"), name("b")])], 5_i64, 0_i64);
    let mut source = script(vec![
        Step::failed("group"),
        Step::failed("a"),
        Step::failed("b"),
    ]);
    let (events, observers) = observing();
    let services = Services {
        access: None,
        budget: None,
        caller: None,
        observers: &observers,
        cooldown,
    };
    let mut request = request(GROUP);
    let error = one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap_err();
    let seen = events.seen.lock().unwrap().clone();
    (source.script.calls, seen, error.class())
}

#[tokio::test(start_paused = true)]
async fn walk_without_the_seam_answers_the_same() {
    let recording = Recording {
        events: Arc::new(Events::default()),
        cooled: Mutex::new(Vec::new()),
    };
    let plain = failing_walk(None).await;
    let triggered = failing_walk(Some(&recording)).await;
    assert_eq!(plain, triggered);
    assert_eq!(recording.cooled.lock().unwrap().len(), 2_usize);
}
