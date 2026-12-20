#![cfg(test)]

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use betterlite_config::sections::vertex_credential_sources::credential_source::{
    ConfiguredCredentials, CredentialSource,
};
use betterlite_core::api::realtime_connect::token::{
    VertexAccessTokenSource as _, VertexTokenError,
};
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};

use crate::credential_sources::error::CredentialSourceError;
use crate::credential_sources::sdk::CredentialClock;
use crate::token_cache::CredentialCache;
use crate::token_cache::error::CredentialCacheError;
use crate::token_cache::executor::{CredentialExecutor, LoadedCredential};
use crate::token_cache::record::CredentialSnapshot;
use crate::token_cache::state::TokenState;

struct FixedClock(SystemTime);

impl CredentialClock for FixedClock {
    fn now(&self) -> SystemTime {
        self.0
    }
}

enum Reply {
    Access {
        token: &'static str,
        project: &'static str,
    },
    LoadFailure,
}

struct FakeExecutor {
    reply: Reply,
    seen: Mutex<Vec<Option<ConfiguredCredentials>>>,
    seen_projects: Mutex<Vec<Option<String>>>,
}

impl FakeExecutor {
    fn new(reply: Reply) -> Self {
        Self {
            reply,
            seen: Mutex::new(Vec::new()),
            seen_projects: Mutex::new(Vec::new()),
        }
    }

    fn seen_credentials(&self) -> Vec<Option<ConfiguredCredentials>> {
        self.seen.lock().unwrap().clone()
    }

    fn seen_projects(&self) -> Vec<Option<String>> {
        self.seen_projects.lock().unwrap().clone()
    }
}

impl CredentialExecutor for FakeExecutor {
    fn load<'borrow>(
        &'borrow self,
        credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        self.seen.lock().unwrap().push(credentials.cloned());
        self.seen_projects
            .lock()
            .unwrap()
            .push(project.map(str::to_owned));
        let reply = match self.reply {
            Reply::Access {
                token,
                project: access_project,
            } => Ok(LoadedCredential {
                credential: Some(Arc::new(snapshot(token))),
                project: Some(access_project.to_owned()),
            }),
            Reply::LoadFailure => Err(CredentialCacheError::Load(
                CredentialSourceError::MissingProject,
            )),
        };
        Box::pin(async move { reply })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pin<
        Box<dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>> + Send + 'borrow>,
    > {
        let reply = Err(CredentialCacheError::Refresh(
            CredentialSourceError::MissingProject,
        ));
        Box::pin(async move { reply })
    }
}

fn snapshot(token: &str) -> CredentialSnapshot {
    CredentialSnapshot {
        token: Some(SecretString::from(token.to_owned())),
        state: Some(TokenState::Fresh),
        expires_at: None,
        expired: None,
        valid: None,
        quota_project_id: None,
        project_id: None,
    }
}

fn cache(reply: Reply) -> (CredentialCache, Arc<FakeExecutor>) {
    let executor = Arc::new(FakeExecutor::new(reply));
    let shared: Arc<FakeExecutor> = Arc::clone(&executor);
    let cache = CredentialCache::new(Arc::new(FixedClock(SystemTime::UNIX_EPOCH)), shared);
    (cache, executor)
}

#[tokio::test]
async fn the_cache_source_answers_the_token_and_project_from_the_executor() {
    let (cache, executor) = cache(Reply::Access {
        token: "token-value",
        project: "project-a",
    });

    let (token, project) = cache.resolve(None, None).await.unwrap();

    assert_eq!(token.expose_secret(), "token-value");
    assert_eq!(project, "project-a");
    let seen = executor.seen_credentials();
    assert_eq!(seen.len(), 1);
    assert!(matches!(seen.first(), Some(None)));
}

#[tokio::test]
async fn the_cache_source_reads_a_string_credential_as_is() {
    let (cache, executor) = cache(Reply::Access {
        token: "token-value",
        project: "resolved",
    });

    cache
        .resolve(
            Some(&Json::Text("credentials.json".to_owned())),
            Some("project-b"),
        )
        .await
        .unwrap();

    assert_eq!(executor.seen_projects(), vec![Some("project-b".to_owned())]);
    match executor.seen_credentials().first() {
        Some(Some(ConfiguredCredentials::Text(text))) => {
            assert_eq!(text.expose_secret(), "credentials.json");
        }
        _ => panic!("the string credential did not reach the executor as text"),
    }
}

#[tokio::test]
async fn the_cache_source_reads_an_object_credential_as_its_json_text() {
    let (cache, executor) = cache(Reply::Access {
        token: "token-value",
        project: "resolved",
    });
    let document = serde_json::from_str::<Json>(
        r#"{"type":"service_account","project_id":"project-b","private_key":"key","client_email":"sa@project.iam.gserviceaccount.com"}"#,
    )
    .expect("the object parses as JSON");

    cache.resolve(Some(&document), None).await.unwrap();

    match executor.seen_credentials().first() {
        Some(Some(ConfiguredCredentials::Source(CredentialSource::ServiceAccount(account)))) => {
            assert_eq!(account.project_id.as_deref(), Some("project-b"));
            assert_eq!(account.client_email, "sa@project.iam.gserviceaccount.com");
        }
        _ => panic!("the object credential did not reach the executor as its JSON text"),
    }
}

#[tokio::test]
async fn a_load_failure_keeps_the_cache_error_text() {
    let (cache, executor) = cache(Reply::LoadFailure);

    let error = cache
        .resolve(None, Some("project-b"))
        .await
        .expect_err("the load failure propagates");

    assert_eq!(
        error,
        VertexTokenError {
            message: "the vertex credential could not be loaded".to_owned(),
        }
    );
    assert_eq!(executor.seen_projects(), vec![Some("project-b".to_owned())]);
}
