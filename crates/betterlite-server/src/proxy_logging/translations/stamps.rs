use std::time::{SystemTime, UNIX_EPOCH};

use uuid::Uuid;

use crate::guardrails::responses_translation::block_events::BlockStamp;
use crate::guardrails::unified_chat::stamps::StampSource;

// LiteLLM's block events draw each id from its own uuid4 and created_at from time.time()
#[derive(Clone, Copy)]
pub struct ClockStamps {
    pub now: fn() -> SystemTime,
    pub next_id: fn() -> Uuid,
}

impl StampSource for ClockStamps {
    fn stamp(&self) -> BlockStamp {
        BlockStamp {
            response_id: format!("resp_{}", (self.next_id)()),
            message_id: format!("msg_{}", (self.next_id)()),
            created_at: epoch_seconds((self.now)()),
        }
    }
}

// a clock set before 1970 reads as the epoch, like the other block stamps the guardrails write
#[must_use]
pub fn epoch_seconds(now: SystemTime) -> i64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX),
        Err(_before_epoch) => 0_i64,
    }
}
