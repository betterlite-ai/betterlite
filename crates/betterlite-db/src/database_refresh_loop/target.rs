use std::error::Error;
use std::future::Future;
use std::pin::Pin;

use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use secrecy::SecretString;

use crate::database_refresh::access::RefreshTrigger;
use crate::database_refresh::generation::{PoolGeneration, token_label};
use crate::database_refresh::handle::{PoolFuture, PoolProvider};
use crate::database_refresh::replacement::{ReplacementError, replace_locked};

pub type TargetHold<'target> = Box<dyn Send + 'target>;

pub type HoldFuture<'target> = Pin<Box<dyn Future<Output = TargetHold<'target>> + Send + 'target>>;

pub type TargetFuture<'target, PoolError, CallbackError> =
    PoolFuture<'target, (), ReplacementError<PoolError, CallbackError>>;

// What a token refresh holds while it replaces: B713's pool generation or a serving pool recreated in place.
pub trait RefreshTarget<PoolError, CallbackError>: Send + Sync
where
    PoolError: Error + Send + Sync + 'static,
    CallbackError: Error + Send + Sync + 'static,
{
    fn hold(&self) -> HoldFuture<'_>;

    fn replace_held<'target>(
        &'target self,
        url: &'target SecretString,
    ) -> TargetFuture<'target, PoolError, CallbackError>;

    fn mark_refreshed(&self, at: DateTime<Utc>);

    fn log_prefix(&self) -> &str;

    fn credential_label(&self) -> &'static str;

    fn refreshes_tokens(&self) -> bool;
}

impl<P, T, C> RefreshTarget<P::Error, C> for PoolGeneration<P, T, C>
where
    P: PoolProvider + 'static,
    T: RefreshTrigger + 'static,
    C: Error + Send + Sync + 'static,
    P::Handle: 'static,
{
    fn hold<'target>(&'target self) -> HoldFuture<'target> {
        Box::pin(
            self.replacement_lock
                .lock()
                .map(|guard| -> TargetHold<'target> { Box::new(guard) }),
        )
    }

    fn replace_held<'target>(
        &'target self,
        url: &'target SecretString,
    ) -> TargetFuture<'target, P::Error, C> {
        Box::pin(replace_locked(self, url, None))
    }

    fn mark_refreshed(&self, at: DateTime<Utc>) {
        Self::record_refresh(self, at);
    }

    fn log_prefix(&self) -> &str {
        self.options.log_prefix.as_str()
    }

    fn credential_label(&self) -> &'static str {
        token_label(self.options.token_auth)
    }

    fn refreshes_tokens(&self) -> bool {
        self.options.token_auth.is_some()
    }
}
