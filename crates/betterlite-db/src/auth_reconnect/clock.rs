use std::sync::Arc;
use std::time::Instant;

pub trait ReconnectClock: Send + Sync {
    fn now(&self) -> Instant;
}

impl<C> ReconnectClock for Arc<C>
where
    C: ReconnectClock + ?Sized,
{
    fn now(&self) -> Instant {
        self.as_ref().now()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl ReconnectClock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}
