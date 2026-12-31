use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::select;
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;

// Match the gateway's outbound write deadline. A reader that stops polling without
// dropping the body must not keep the upstream and its retained chunks alive.
const CLIENT_WAIT: Duration = Duration::from_secs(30);

pub(super) enum QueueItem<E> {
    Chunk(Vec<u8>),
    End,
    Flush(oneshot::Sender<()>),
    Failed(Arc<E>),
}

pub(super) struct State<E> {
    pub(super) items: VecDeque<QueueItem<E>>,
    pub(super) closed: bool,
}

// The bounded client queue LiteLLM builds with asyncio.Queue(maxsize=...), plus its detach event
pub(super) struct ClientQueue<E> {
    pub(super) capacity: usize,
    pub(super) state: Mutex<State<E>>,
    pub(super) data: Notify,
    pub(super) space: Notify,
    pub(super) client_detached: AtomicBool,
    pub(super) detach: Notify,
}

impl<E> ClientQueue<E> {
    pub(super) fn detach(&self) {
        self.client_detached.store(true, Ordering::SeqCst);
        self.detach.notify_one();
        self.space.notify_one();
    }

    pub(super) fn close(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .closed = true;
        self.data.notify_one();
    }

    // The guard lives in the block, so its storage ends before the wait and the future stays Send
    pub(super) async fn next(&self) -> Option<QueueItem<E>>
    where
        E: Send + Sync,
    {
        loop {
            let (item, closed) = {
                let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                (state.items.pop_front(), state.closed)
            };
            if let Some(queued) = item {
                self.space.notify_one();
                return Some(queued);
            }
            if closed {
                return None;
            }
            self.data.notified().await;
        }
    }

    // Python's _enqueue_for_client: a full queue waits on space or detach, and a completed put wins
    pub(super) async fn enqueue(&self, mut item: QueueItem<E>) -> bool
    where
        E: Send + Sync,
    {
        if self.client_detached.load(Ordering::SeqCst) {
            return false;
        }
        while let Err(returned) = self.push_if_room(item) {
            item = returned;
            if self.client_detached.load(Ordering::SeqCst) {
                return false;
            }
            // a detach notifies the same wait, so the next turn takes the false branch above
            self.space.notified().await;
        }
        self.data.notify_one();
        true
    }

    // One put attempt under the lock; the item comes back while the queue is full
    fn push_if_room(&self, item: QueueItem<E>) -> Result<(), QueueItem<E>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.items.len() >= self.capacity {
            return Err(item);
        }
        state.items.push_back(item);
        drop(state);
        Ok(())
    }

    pub(super) async fn send_http_chunk(&self, bytes: Vec<u8>) -> bool
    where
        E: Send + Sync,
    {
        match timeout(CLIENT_WAIT, self.enqueue(QueueItem::Chunk(bytes))).await {
            Ok(enqueued) => enqueued,
            Err(_) => {
                self.detach();
                false
            }
        }
    }

    // One deadline covers both finding queue space and waiting for acknowledgement.
    async fn until_deadline(&self, work: impl Future<Output = ()>) {
        if timeout(CLIENT_WAIT, work).await.is_err() {
            self.detach();
        }
    }

    // A provider can finish while the router is still deciding whether to replace the last chunk.
    pub(super) async fn flush(&self)
    where
        E: Send + Sync,
    {
        self.until_deadline(async {
            let (ready, consumed) = oneshot::channel();
            if self.enqueue(QueueItem::Flush(ready)).await {
                let _settled = select(consumed, Box::pin(self.wait_detached())).await;
            }
        })
        .await;
    }

    // Removing the exception under the same queue lock as next() gives it exactly
    // one owner, even if a reader resumes at the deadline.
    pub(super) async fn failure_consumed(&self, error: &Arc<E>, http: bool) -> bool
    where
        E: Send + Sync,
    {
        let mut queued = false;
        let delivery = async {
            queued = self.enqueue(QueueItem::Failed(Arc::clone(error))).await;
            if queued {
                self.wait_detached().await;
            }
        };
        if http {
            self.until_deadline(delivery).await;
        } else {
            delivery.await;
        }
        queued && !self.take_all_contains(error)
    }

    async fn wait_detached(&self)
    where
        E: Send + Sync,
    {
        let notified = self.detach.notified();
        if self.client_detached.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }

    // Python's _exception_left_unconsumed: drain everything left and match that one exception
    pub(super) fn take_all_contains(&self, error: &Arc<E>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut found = false;
        while let Some(item) = state.items.pop_front() {
            if let QueueItem::Failed(queued) = item
                && Arc::ptr_eq(&queued, error)
            {
                found = true;
            }
        }
        drop(state);
        self.space.notify_one();
        found
    }
}
