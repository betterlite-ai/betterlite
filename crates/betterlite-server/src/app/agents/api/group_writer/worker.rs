use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::{
    GroupAppend, PortFailure, PublicGroupConfigWriter, PublicGroupStore,
};
use futures_util::future::{Either, select};
use tokio::sync::oneshot;

use super::{Edit, GroupWriteError, SettingsGroupWriter, port_failure, publish};
use crate::state::shared::Shared;

const CAPACITY: usize = 32;

struct Publication {
    edit: Edit,
    running: Arc<dyn PublicGroupStore>,
    reply: oneshot::Sender<Result<Option<Vec<String>>, GroupWriteError>>,
}

// None means no worker is running. An empty queue still has a publication in progress.
#[derive(Default)]
pub(crate) struct Queue(Mutex<Option<VecDeque<Publication>>>);

impl Queue {
    fn next(&self) -> Option<Publication> {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let next = pending.as_mut()?.pop_front();
        if next.is_none() {
            *pending = None;
        }
        next
    }

    fn submit(&self, job: Publication) -> Result<Option<Publication>, GroupWriteError> {
        let mut pending = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(queue) = pending.as_mut() {
            if queue.len() >= CAPACITY {
                return Err(GroupWriteError::Busy);
            }
            queue.push_back(job);
            Ok(None)
        } else {
            *pending = Some(VecDeque::new());
            Ok(Some(job))
        }
    }
}

async fn drain(shared: Arc<Shared>, pending: Arc<Queue>, first: Publication) {
    let mut current = Some(first);
    while let Some(mut job) = current {
        if !job.reply.is_closed() {
            let saving = Box::pin(publish(&shared, job.edit, job.running.as_ref()));
            let outcome = match select(Box::pin(job.reply.closed()), saving).await {
                Either::Left(((), _saving)) => None,
                Either::Right((result, _closed)) => Some(result),
            };
            if let Some(result) = outcome {
                let _sent = job.reply.send(result);
            }
        }
        current = pending.next();
    }
}

impl SettingsGroupWriter {
    async fn submit(
        &self,
        edit: Edit,
        running: Arc<dyn PublicGroupStore>,
    ) -> Result<Option<Vec<String>>, GroupWriteError> {
        let (reply, result) = oneshot::channel();
        if let Some(first) = self.pending.submit(Publication {
            edit,
            running,
            reply,
        })? {
            let worker = drain(Arc::clone(&self.shared), Arc::clone(&self.pending), first);
            let _task = self.shared.http.tracker.spawn(worker);
        }
        result.await?
    }
}

#[async_trait]
impl PublicGroupConfigWriter for SettingsGroupWriter {
    async fn append_public_group(
        &self,
        append: GroupAppend,
        groups: Arc<dyn PublicGroupStore>,
    ) -> Result<Option<Vec<String>>, PortFailure> {
        self.submit(Edit::Append(append), groups)
            .await
            .map_err(port_failure)
    }

    async fn save_public_groups(
        &self,
        groups: &[String],
        running: Arc<dyn PublicGroupStore>,
    ) -> Result<(), PortFailure> {
        self.submit(Edit::Replace(groups.to_vec()), running)
            .await
            .map(drop)
            .map_err(port_failure)
    }
}
