use std::fmt::Debug;
use std::sync::{Arc, Mutex, PoisonError};

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

use super::types::Warning;
use super::world::State;

pub(super) struct Warnings {
    pub state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct Fields {
    message: String,
    class: String,
    index: Option<u64>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "error" {
            value.clone_into(&mut self.class);
        }
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        if field.name() == "index" {
            self.index = Some(value);
        }
    }
}

impl<S: Subscriber> Layer<S> for Warnings {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let stage = if fields.message.contains("could not prepare row") {
            "prepare"
        } else if fields.message.contains("Unable to create audit log") {
            "audit"
        } else {
            return;
        };
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .warnings
            .push(Warning {
                stage: stage.to_owned(),
                class: fields.class,
                index: fields.index,
            });
    }
}
