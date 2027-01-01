use std::io;
use std::sync::Arc;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::time::{Duration, Instant};

use betterlite_router::strategy_registration::complexity::gateway::GatewayError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use secrecy::SecretString;
use tokio::runtime::{Builder, Handle, RuntimeFlavor};
use tokio::task::unconstrained;
use tokio::time::{Instant as TimerInstant, timeout_at};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub type SecretRead = Result<Option<SecretString>, SecretLookupError>;
pub type SecretLookupFn = Arc<dyn Fn(&'static str) -> BoxFuture<'static, SecretRead> + Send + Sync>;

// get_secret_str for the sync registration, which waits for the lookup up to `wait`
pub struct SecretReader {
    pub lookup: SecretLookupFn,
    pub runtime: Handle,
    pub tasks: TaskTracker,
    pub wait: Duration,
}

// a lookup that did not answer at once: its deadline, the token that stops it and where its answer goes
pub(crate) struct Pending {
    pub(crate) name: &'static str,
    pub(crate) deadline: Instant,
    pub(crate) stop: CancellationToken,
    pub(crate) sender: SyncSender<Result<SecretRead, io::Error>>,
}

impl SecretReader {
    pub fn read(&self, name: &'static str) -> Result<Option<SecretString>, GatewayError> {
        // one deadline bounds the worker's start, the lookup and this wait
        let deadline = Instant::now()
            .checked_add(self.wait)
            .unwrap_or_else(Instant::now);
        let stop = CancellationToken::new();
        let (sender, receiver) = sync_channel(1);
        let pending = Pending {
            name,
            deadline,
            stop: stop.clone(),
            sender,
        };
        // registration can hold a current_thread runtime's only thread, and nothing that runtime drives moves then
        let reading = if self.runtime.runtime_flavor() == RuntimeFlavor::CurrentThread {
            let lookup = Arc::clone(&self.lookup);
            let driven = move || pending.drive_on_own_runtime(&lookup);
            self.tasks.spawn_blocking_on(driven, &self.runtime)
        } else {
            let _context = self.runtime.enter();
            let mut lookup = (self.lookup)(name);
            // the environment answers at once, so only a lookup that yields goes on to a task
            if let Some(found) = unconstrained(&mut lookup).now_or_never() {
                return found.map_err(|source| GatewayError::Secret { name, source });
            }
            self.tasks
                .spawn_on(pending.drive_on_server(lookup), &self.runtime)
        };
        match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(found)) => found.map_err(|source| GatewayError::Secret { name, source }),
            Ok(Err(source)) => Err(GatewayError::SecretRuntime { name, source }),
            Err(source) => {
                stop.cancel();
                reading.abort();
                Err(GatewayError::SecretWait { name, source })
            }
        }
    }
}

impl Pending {
    // the lookup and its timers belong to the runtime that drives them, so the lookup is made on that runtime
    pub(crate) fn drive_on_own_runtime(self, lookup: &SecretLookupFn) {
        let own = match Builder::new_current_thread().enable_all().build() {
            Ok(built) => built,
            Err(error) => {
                let _answered = self.sender.send(Err(error));
                return;
            }
        };
        let _inside = own.enter();
        if let Some(found) = own.block_on(self.bounded(lookup(self.name))) {
            let _answered = self.sender.send(Ok(found));
        }
    }

    async fn drive_on_server(self, lookup: BoxFuture<'static, SecretRead>) {
        if let Some(found) = self.bounded(lookup).await {
            let _answered = self.sender.send(Ok(found));
        }
    }

    // work that starts past the deadline is dropped unpolled, and the caller's stop drops it mid-lookup
    async fn bounded(&self, lookup: BoxFuture<'static, SecretRead>) -> Option<SecretRead> {
        if Instant::now() >= self.deadline {
            return None;
        }
        let reading = self.stop.run_until_cancelled(lookup);
        timeout_at(TimerInstant::from_std(self.deadline), reading)
            .await
            .ok()
            .flatten()
    }
}

// get_secret_str over the live environment and the configured secret manager
pub fn live_lookup(secrets: LiveSecrets) -> SecretLookupFn {
    Arc::new(move |name: &'static str| {
        let reading = secrets.clone();
        async move { reading.secret_str(name).await }.boxed()
    })
}
