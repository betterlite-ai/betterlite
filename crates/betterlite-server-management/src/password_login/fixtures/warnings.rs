use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

#[derive(Clone, Default)]
pub(super) struct Warnings(pub(super) Arc<Mutex<Vec<String>>>);

impl<S> Layer<S> for Warnings
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        event.record(&mut self.clone());
    }
}

#[cfg_attr(test, mutants::skip)]
impl Visit for Warnings {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message"
            && format!("{value:?}").contains("Login-time breach screening could not update")
        {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push("breach_stamp".to_owned());
        }
    }
}
