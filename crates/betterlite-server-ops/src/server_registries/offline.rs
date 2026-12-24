#![cfg(any(test, feature = "testing"))]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_passthrough::pass_through_credentials::PassThroughSecrets;
use betterlite_vertex::credential_sources::sdk::SystemClock;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot as VertexCredentialSnapshot;
use tokio::sync::Mutex as AsyncMutex;

use super::PassThroughState;

// a Vertex load in a test finds no credentials, so nothing asks Google for a token
struct NoCredentials;

impl CredentialExecutor for NoCredentials {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow VertexCredentialSnapshot,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VertexCredentialSnapshot, CredentialCacheError>>
                + Send
                + 'borrow,
        >,
    > {
        Box::pin(async {
            Ok(VertexCredentialSnapshot {
                token: None,
                state: None,
                expires_at: None,
                expired: None,
                valid: None,
                quota_project_id: None,
                project_id: None,
            })
        })
    }
}

impl PassThroughState {
    // the state of a proxy with no pass-through config: no deployments, no routes, no provider for any model and no Vertex credentials
    #[must_use]
    pub fn offline() -> Self {
        let secrets = PassThroughSecrets {
            environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
            lookup: Arc::new(SecretLookup::environment_only()),
        };
        Self::new(
            Arc::new(SystemClock),
            Arc::new(NoCredentials),
            Arc::new(|_model: &str, _provider: Option<&str>| None),
            CredentialSnapshot::default(),
            secrets,
        )
    }
}
