use std::future::{Future, Ready, ready};
use std::io;

use betterlite_db::oauth_token_resolution::UserTokenCaches;
use betterlite_mcp::byok_token_exchange::ports::{ByokCredentialSink, SinkError};
use secrecy::SecretString;

use super::support::Journal;

pub(crate) struct FakeByok {
    pub(crate) journal: Journal,
}

impl ByokCredentialSink for FakeByok {
    fn store_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
        _credential: &SecretString,
    ) -> impl Future<Output = Result<(), SinkError>> + Send {
        ready(Ok(()))
    }

    fn invalidate_cache(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<(), SinkError>> + Send {
        record_ready(&self.journal, "byok", user_id, server_id)
    }
}

pub(crate) struct FakeTokens {
    pub(crate) journal: Journal,
}

impl UserTokenCaches for FakeTokens {
    type CacheError = io::Error;

    fn invalidate_discovery_lists(&self, _server_id: &str) {}

    fn invalidate_oauth_store(
        &self,
        user_id: &str,
        server_id: &str,
    ) -> impl Future<Output = Result<(), io::Error>> + Send {
        record_ready(&self.journal, "tokens", user_id, server_id)
    }

    fn delete_legacy(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> impl Future<Output = Result<(), io::Error>> + Send {
        ready(Ok(()))
    }
}

fn record_ready<E>(
    journal: &Journal,
    kind: &str,
    user_id: &str,
    server_id: &str,
) -> Ready<Result<(), E>> {
    journal.record(format!("{kind}:{user_id}:{server_id}"));
    ready(Ok(()))
}
