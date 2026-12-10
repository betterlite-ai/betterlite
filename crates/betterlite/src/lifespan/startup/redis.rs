use betterlite_server_ops::coord_redis_boot::settings::CoordinationGeneralSettings;

use super::Runner;
use crate::lifespan::error::LifespanError;
use crate::startup_checks::presence::RedisPresence;
use crate::startup_checks::transaction_buffer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RedisSelection {
    usage: bool,
    buffer: bool,
}

impl RedisSelection {
    pub(super) const fn usage_presence(self) -> RedisPresence {
        if self.usage {
            RedisPresence::Present
        } else {
            RedisPresence::Absent
        }
    }

    pub(super) const fn buffer_presence(self) -> RedisPresence {
        if self.buffer {
            RedisPresence::Present
        } else {
            RedisPresence::Absent
        }
    }
}

pub(super) async fn select_redis(
    runner: &mut Runner<'_>,
    coordination: &CoordinationGeneralSettings,
) -> Result<RedisSelection, LifespanError> {
    let usage = runner.inputs.startup.select_usage_redis().await?;
    let buffer = if usage {
        true
    } else if transaction_buffer::wants_buffer_redis(coordination) {
        runner.inputs.startup.build_buffer_redis().await?
    } else {
        false
    };
    Ok(RedisSelection { usage, buffer })
}
