use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use tokio_util::task::TaskTracker;

use crate::key_create::effects::{CreateEvents as _, GeneratedDelivery, SupervisedCreateEvents};
use crate::key_create::tests::support::{caller_with_role, request};
use crate::key_persistence::Row;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_management::key_events::types::{GeneratedEvent, KeyEventCaller};

struct Recording(Arc<Mutex<Vec<Option<String>>>>);

#[async_trait]
impl GeneratedDelivery for Recording {
    async fn deliver(
        self: Arc<Self>,
        _event: GeneratedEvent,
        _caller: KeyEventCaller,
        changed_by: Option<String>,
    ) {
        self.0.lock().expect("deliveries").push(changed_by);
    }
}

fn response() -> GenerateKeyResponse {
    let mut row = Row::new();
    row.insert("token".to_owned(), JsonData::String("sk-plain".to_owned()));
    row.insert("token_id".to_owned(), JsonData::String("hash-1".to_owned()));
    GenerateKeyResponse::read(&TypedValue {
        json: JsonData::Object(row),
    })
    .expect("a response")
}

#[tokio::test]
async fn scheduled_delivery_runs() {
    let tracker = TaskTracker::new();
    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let events = SupervisedCreateEvents {
        tasks: &tracker,
        delivery: Arc::new(Recording(Arc::clone(&seen))),
    };
    events.schedule_generated(
        GeneratedEvent {
            data: request("{}"),
            response: response(),
        },
        caller_with_role(None).key_event_caller(),
        Some("dashboard-user"),
    );
    tracker.close();
    tracker.wait().await;
    assert_eq!(
        *seen.lock().expect("deliveries"),
        vec![Some("dashboard-user".to_owned())]
    );
}
