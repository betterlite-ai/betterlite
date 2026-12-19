#![allow(
    clippy::disallowed_types,
    reason = "RedisDailyTags and MemoryDailyTags read Started.spend_runtime's OnceLock slot, which the lifespan start fills once the spend runtime is installed"
)]

use std::sync::{Arc, OnceLock};

use betterlite_db::spend_commit::daily::postgres::PostgresDailyChunks;
use betterlite_db::spend_flush::daily::DailyCommitParts;
use betterlite_db::spend_flush::redis::lease::SpendPodLease;
use betterlite_db::spend_flush::redis::tags::{
    DailyTagCommit as _, MemoryTagFlush, RedisTagFlush, TagCommitFailure,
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

#[derive(Clone, Copy)]
enum TagCommitTarget {
    Redis,
    Memory,
}

#[derive(Clone, Copy)]
struct TagCommitSource<'adapter> {
    runtime: &'adapter Arc<OnceLock<Arc<SpendRuntime>>>,
    parts: &'adapter Arc<DailyCommitParts<PostgresDailyChunks>>,
    target: TagCommitTarget,
}

impl RedisDailyTags {
    const fn source(&self) -> TagCommitSource<'_> {
        TagCommitSource {
            runtime: &self.runtime,
            parts: &self.parts,
            target: TagCommitTarget::Redis,
        }
    }
}

impl MemoryDailyTags {
    const fn source(&self) -> TagCommitSource<'_> {
        TagCommitSource {
            runtime: &self.runtime,
            parts: &self.parts,
            target: TagCommitTarget::Memory,
        }
    }
}

fn tag_commit_error<Failure>(error: &Failure) -> JobBodyError
where
    Failure: TagCommitFailure,
{
    if error.is_cancelled() {
        JobBodyError::Cancelled
    } else {
        JobBodyError::Message {
            message: error.to_string(),
        }
    }
}

async fn commit_tags(source: TagCommitSource<'_>, retries: u32) -> Result<(), JobBodyError> {
    let Some(runtime) = source.runtime.get() else {
        tracing::debug!("no spend runtime is installed");
        return Ok(());
    };
    // Both shutdown paths cancel runtime.shutdown_signal before the last flush, so each call commits under its own token.
    let shutdown = CancellationToken::new();
    match source.target {
        TagCommitTarget::Redis => {
            let lease: &dyn SpendPodLease = runtime.leases.as_ref();
            let flush = RedisTagFlush {
                publisher: Arc::clone(&runtime.publisher),
                buffer: &runtime.redis_buffer,
                lease,
                queue: &runtime.daily.tag,
                parts: source.parts,
                commits: &runtime.tasks,
                shutdown: &shutdown,
            };
            flush
                .commit_daily_tag_spend(retries)
                .await
                .as_ref()
                .map_err(tag_commit_error)
                .copied()
        }
        TagCommitTarget::Memory => {
            let flush = MemoryTagFlush {
                queue: &runtime.daily.tag,
                parts: source.parts,
                commits: &runtime.tasks,
                shutdown: &shutdown,
            };
            flush
                .commit_daily_tag_spend(retries)
                .await
                .as_ref()
                .map_err(tag_commit_error)
                .copied()
        }
    }
}

impl DailyTagCommitPort for RedisDailyTags {
    fn commit_daily_tag_spend(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        Box::pin(commit_tags(self.source(), retries))
    }
}

impl DailyTagCommitPort for MemoryDailyTags {
    fn commit_daily_tag_spend(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        Box::pin(commit_tags(self.source(), retries))
    }
}

mod tests;
