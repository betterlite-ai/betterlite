use std::time::SystemTime;

use crate::guardrails::unified_guardrail::apply_record::InvocationClock;

// the invocation record's clock port over the process clock
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl InvocationClock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}
