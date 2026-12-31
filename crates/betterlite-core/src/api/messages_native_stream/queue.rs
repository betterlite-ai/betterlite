use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::select;
use tokio::sync::{Notify, oneshot};
use tokio::time::timeout;

// Match the gateway's outbound write deadline so a stalled reader cannot retain the pump.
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
}

impl<E: Send + Sync> ClientQueue<E> {
    // The guard lives in the block, so its storage ends before the wait and the future stays Send
    pub(super) async fn next(&self) -> Option<QueueItem<E>> {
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
    pub(super) async fn enqueue(&self, mut item: QueueItem<E>) -> bool {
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

    // One deadline covers both finding queue space and waiting for acknowledgement.
    async fn until_deadline<Work>(&self, work: Work)
    where
        Work: Future<Output = ()> + Send,
    {
        if timeout(CLIENT_WAIT, work).await.is_err() {
            self.detach();
        }
    }

    // At EOF the router must decide whether to replace the last chunk before billing.
    pub(super) async fn write_http(&self, chunk: Option<Vec<u8>>) -> bool {
        let (item, acknowledgement) = match chunk {
            Some(bytes) => (QueueItem::Chunk(bytes), None),
            None => {
                let (ready, consumed) = oneshot::channel();
                (QueueItem::Flush(ready), Some(consumed))
            }
        };
        let mut queued = false;
        self.until_deadline(async {
            queued = self.enqueue(item).await;
            if queued && let Some(consumed) = acknowledgement {
                let _settled = select(consumed, Box::pin(self.wait_detached())).await;
            }
        })
        .await;
        queued
    }

    // Taking the exception under the reader's lock gives it one owner even at the deadline.
    pub(super) async fn failure_consumed(&self, error: &Arc<E>, http: bool) -> bool {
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

    async fn wait_detached(&self) {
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
