use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;

use crate::server::chat_setup::vertex_embedding::credential_parts;
use crate::state::ServerState;

type Pending<'borrow, Value> =
    Pin<Box<dyn Future<Output = Result<Value, CredentialCacheError>> + Send + 'borrow>>;

// _prepare_vertex_auth_headers builds a VertexBase per call, so each load's SDK handle goes once its token is out
pub(super) struct RequestLoader {
    pub(super) server: Arc<ServerState>,
}

impl CredentialExecutor for RequestLoader {
    fn load<'borrow>(
        &'borrow self,
        credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pending<'borrow, LoadedCredential> {
        Box::pin(async move {
            let shared = &self.server.shared;
            let (_clock, executor) =
                credential_parts(&self.server.config, &shared.client, &shared.aws_credentials);
            executor.load(credentials, project).await
        })
    }

    // the HTTP route's cache lives for one call and only holds the token it just loaded, which is fresh
    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pending<'borrow, CredentialSnapshot> {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }
}
