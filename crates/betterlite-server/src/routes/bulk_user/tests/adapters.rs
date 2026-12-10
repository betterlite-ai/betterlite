use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_secrets::error::SecretError;
use betterlite_secrets::secret_codec::NonceSource;
use betterlite_server_management::bulk_user_write::ports::MemberSpendInvalidation as _;
use betterlite_server_management::user_bulk_create::ports::Collaborators as _;

use super::{application, database};
use crate::app::spend::cli_writer_store;
use crate::routes::bulk_user::Backend;
use crate::routes::bulk_user::backend::{Dependencies, SharedNonces};
use crate::routes::bulk_user::collaborators::Creation;
use crate::routes::bulk_user::error::CollaboratorError;
use crate::state::auth_key_lookup::Slot;

#[tokio::test]
async fn production_collaborators() {
    let (fixture, client, connections) = database().await;
    client.batch_execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_email) VALUES ('one','ONE@example.com'),('two','two@example.com')"#).await.unwrap();
    let state = application(&fixture);
    Slot::install(&state).await.unwrap();
    let live = state.auth_key_lookup.invalidation.get().unwrap();
    let backend = Backend {
        server: Arc::clone(&state),
        store: cli_writer_store(&state).unwrap(),
        organizations: Router::new(),
        dependencies: Dependencies::from_environment(&state.shared.environment),
    };
    let creation = Creation {
        backend: &backend,
        invalidation: live,
    };
    verify_collaborators(&creation).await;
    invalidate_membership(&backend, live).await;
    drop(client);
    drop(connections);
    fixture.close_async().await.unwrap();
}

#[derive(Default)]
struct Broadcast(Mutex<Vec<String>>);

#[async_trait]
impl InvalidationTransport for Broadcast {
    async fn publish(&self, _key: &str, _value: Option<f64>, _ttl: Option<f64>) {}
    async fn evict_and_broadcast(&self, cache_keys: &[String], _local: &dyn LocalEviction) {
        self.0.lock().unwrap().extend_from_slice(cache_keys);
    }
}

async fn invalidate_membership(backend: &Backend, live: &AuthInvalidation) {
    let recorded = Arc::new(Broadcast::default());
    let invalidation = AuthInvalidation {
        auth: Arc::clone(&live.auth),
        usage: None,
        spend: Arc::clone(&live.spend),
        clock: Arc::clone(&live.clock),
        access_group_ttl: live.access_group_ttl,
        transport: Arc::<Broadcast>::clone(&recorded),
    };
    let creation = Creation {
        backend,
        invalidation: &invalidation,
    };
    creation.invalidate("one", "team").await.unwrap();
    let messages = recorded.0.lock().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(
        messages
            .iter()
            .all(|key| key.contains("one") && key.contains("team"))
    );
    drop(messages);
}

async fn verify_collaborators(creation: &Creation<'_>) {
    assert_eq!(creation.billable_count().await.unwrap(), 2);
    assert_eq!(
        creation
            .users_by_ids(&["two".to_owned()])
            .await
            .unwrap()
            .first()
            .unwrap()
            .user_id,
        "two"
    );
    assert_eq!(
        creation
            .users_by_emails(&["one@example.com".to_owned()])
            .await
            .unwrap()
            .first()
            .unwrap()
            .user_id,
        "one"
    );
    verify_permission(creation).await;
}

async fn verify_permission(creation: &Creation<'_>) {
    assert_eq!(
        Creation::error_kind(&CollaboratorError::MissingRow),
        "BulkUserCollaborator"
    );
    assert!(Creation::http_detail(&CollaboratorError::MissingRow).is_none());
    assert_ne!(creation.new_id(), creation.new_id());
    let mut fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"object_permission":{"mcp_servers":[]}}"#).unwrap();
    creation.set_permission(&mut fields).await.unwrap();
    assert!(fields.contains_key("object_permission_id"));
    assert!(!fields.contains_key("object_permission"));
}

#[test]
fn injected_timezone_uses_the_bundled_database() {
    let dependencies = Dependencies::from_environment(&BTreeMap::new());
    let zone = dependencies.timezone.get("America/New_York").unwrap();
    assert_eq!(zone.iana_name(), Some("America/New_York"));
}

#[test]
fn shared_nonces_delegate_to_the_injected_source() {
    let nonces = SharedNonces(Arc::new(FilledNonces));
    let mut buffer = [0_u8; 4];
    nonces.fill(&mut buffer).unwrap();
    assert_eq!(buffer, [9_u8; 4]);
}

struct FilledNonces;

impl NonceSource for FilledNonces {
    fn fill(&self, nonce: &mut [u8]) -> Result<(), SecretError> {
        nonce.fill(9);
        Ok(())
    }
}
