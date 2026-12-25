use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_credential_sources::vertex_settings::AdcEnvironment;
use betterlite_vertex::credential_sources::aws::AwsCredentialsSource;
use betterlite_vertex::credential_sources::files::StdFiles;
use betterlite_vertex::credential_sources::handles::{LoadDeps, load_auth};
use betterlite_vertex::credential_sources::sdk::{CredentialClock, GoogleAuth};
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;

type Pending<'borrow, Value> =
    Pin<Box<dyn Future<Output = Result<Value, CredentialCacheError>> + Send + 'borrow>>;

// the SDK handle reports no expiry, so the request-scoped cache treats the token it just signed as fresh
const ASSUMED_TOKEN_LIFETIME: Duration = Duration::from_secs(600);

// VertexBase.load_auth over the SDK builders, built once per count request so no credential outlives the answer
pub(super) struct RouteCredentials {
    pub(super) environment: AdcEnvironment,
    pub(super) google: GoogleAuth,
    pub(super) clock: Arc<dyn CredentialClock>,
    pub(super) aws: Arc<dyn AwsCredentialsSource>,
}

impl CredentialExecutor for RouteCredentials {
    fn load<'borrow>(
        &'borrow self,
        credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pending<'borrow, LoadedCredential> {
        Box::pin(async move {
            let files = StdFiles;
            let deps = LoadDeps {
                environment: &self.environment,
                files: &files,
                http: &self.google,
                aws: Arc::clone(&self.aws),
                clock: Arc::clone(&self.clock),
            };
            let loaded = load_auth(credentials, project, &deps)
                .await
                .map_err(CredentialCacheError::Load)?;
            let token = loaded
                .handle
                .access_token()
                .await
                .map_err(CredentialCacheError::Load)?;
            let snapshot = CredentialSnapshot {
                token: Some(token),
                state: None,
                expires_at: self.clock.now().checked_add(ASSUMED_TOKEN_LIFETIME),
                expired: None,
                valid: None,
                quota_project_id: None,
                project_id: Some(loaded.project.clone()),
            };
            Ok(LoadedCredential {
                credential: Some(Arc::new(snapshot)),
                project: Some(loaded.project),
            })
        })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pending<'borrow, CredentialSnapshot> {
        Box::pin(async move {
            // the assumed lifetime outlives any request, so this cache can only be asked for a credential it never stored
            Err(CredentialCacheError::MissingCredentials)
        })
    }
}
