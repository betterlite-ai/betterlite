#![allow(
    clippy::disallowed_types,
    reason = "RedisDailyTags and MemoryDailyTags read Started.spend_runtime's OnceLock slot, which the lifespan start fills once the spend runtime is installed"
)]

use std::sync::{Arc, OnceLock};

use betterlite_db::spend_commit::daily::postgres::PostgresDailyChunks;
use betterlite_db::spend_flush::daily::DailyCommitParts;
use betterlite_db::spend_flush::redis::lease::SpendPodLease;
use betterlite_db::spend_flush::redis::tags::{
    DailyTagCommit as _, MemoryTagFlush, RedisTagFlush, TagCommitFailure as _,
};
use betterlite_server::spend::runtime::SpendRuntime;
use tokio_util::sync::CancellationToken;

use super::super::bodies::error::JobBodyError;
use super::super::bodies::ports::DailyTagCommitPort;
use crate::job_scheduler::BoxFuture;

pub struct RedisDailyTags {
    pub runtime: Arc<OnceLock<Arc<SpendRuntime>>>,
    pub parts: Arc<DailyCommitParts<PostgresDailyChunks>>,
}

pub struct MemoryDailyTags {
    pub runtime: Arc<OnceLock<Arc<SpendRuntime>>>,
    pub parts: Arc<DailyCommitParts<PostgresDailyChunks>>,
}

impl DailyTagCommitPort for RedisDailyTags {
    fn commit_daily_tag_spend(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        Box::pin(async move {
            let Some(runtime) = self.runtime.get() else {
                tracing::debug!("no spend runtime is installed");
                return Ok(());
            };
            // Both shutdown paths cancel runtime.shutdown_signal before the last flush, so each call commits under its own token.
            let shutdown = CancellationToken::new();
            let lease: &dyn SpendPodLease = runtime.leases.as_ref();
            let flush = RedisTagFlush {
                publisher: Arc::clone(&runtime.publisher),
                buffer: &runtime.redis_buffer,
                lease,
                queue: &runtime.daily.tag,
                parts: &self.parts,
                commits: &runtime.tasks,
                shutdown: &shutdown,
            };
            match flush.commit_daily_tag_spend(retries).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    if error.is_cancelled() {
                        Err(JobBodyError::Cancelled)
                    } else {
                        Err(JobBodyError::Message {
                            message: error.to_string(),
                        })
                    }
                }
            }
        })
    }
}

impl DailyTagCommitPort for MemoryDailyTags {
    fn commit_daily_tag_spend(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        Box::pin(async move {
            let Some(runtime) = self.runtime.get() else {
                tracing::debug!("no spend runtime is installed");
                return Ok(());
            };
            let shutdown = CancellationToken::new();
            let flush = MemoryTagFlush {
                queue: &runtime.daily.tag,
                parts: &self.parts,
                commits: &runtime.tasks,
                shutdown: &shutdown,
            };
            match flush.commit_daily_tag_spend(retries).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    if error.is_cancelled() {
                        Err(JobBodyError::Cancelled)
                    } else {
                        Err(JobBodyError::Message {
                            message: error.to_string(),
                        })
                    }
                }
            }
        })
    }
}

mod tests;
