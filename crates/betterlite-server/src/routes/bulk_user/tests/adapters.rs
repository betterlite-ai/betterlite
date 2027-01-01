use std::collections::BTreeMap;
use std::env;
use std::error::Error as _;
use std::fs::{create_dir_all, remove_dir_all, write};
use std::process;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::master_key_admin::master_key_admin_auth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::key_user_writes::retry::WriteClock;
use betterlite_db::migration_ledger::lock::{JitterSource, LockError};
use betterlite_db::team_rows::member::MemberBase;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_secrets::error::SecretError;
use betterlite_secrets::secret_codec::NonceSource;
use betterlite_server_management::bulk_user_write::ports::MemberSpendInvalidation as _;
use betterlite_server_management::member_request_contracts::members::{
    OneOrMany, OrgMember, OrganizationMemberAddRequest,
};
use betterlite_server_management::user_bulk_create::ports::Collaborators as _;
use betterlite_server_management::user_bulk_create::ports::OrganizationCall;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use tokio_postgres::Client;

use super::{application, database};
use crate::routes::bulk_user::Backend;
use crate::routes::bulk_user::backend::{Dependencies, JitterFactory, SharedNonces};
use crate::routes::bulk_user::collaborators::Creation;
use crate::routes::bulk_user::error::CollaboratorError;
use crate::routes::organization_members;
use crate::routes::tests::{ReplicaPair, empty_config, state_over};
use crate::state::auth_key_lookup::Slot;
use crate::state::shared::routed_stores;

#[tokio::test]
async fn bulk_user_reads_follow_the_replica_and_billable_count_only_needs_the_writer() {
    let pair = ReplicaPair::open().await;
    pair.seed(
        r#"INSERT INTO "LiteLLM_UserTable" (user_id, user_email)
           VALUES ('SIDE-user', 'SIDE@example.com')"#,
    )
    .await;
    let config = empty_config();
    let state = state_over(&config, pair.serving(&config));
    Slot::install(&state).await.unwrap();
    let composed = Slot::composed(&state.auth_key_lookup).unwrap();
    let backend = Backend {
        server: Arc::clone(&state),
        stores: routed_stores(&state).unwrap(),
        organizations: organization_members::routes(&state),
        dependencies: Dependencies::from_environment(&state.shared.environment),
    };
    let creation = Creation {
        backend: &backend,
        invalidation: &composed.invalidation,
    };
    let ids = ["writer-user".to_owned(), "replica-user".to_owned()];
    let rows = creation.users_by_ids(&ids).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows.first().unwrap().user_id, "replica-user");
    pair.stores.reader.pool.as_ref().unwrap().close();
    assert_eq!(creation.billable_count().await.unwrap(), 1);
    pair.degrade();
    let fallback = creation.users_by_ids(&ids).await.unwrap();
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback.first().unwrap().user_id, "writer-user");
    pair.close().await;
}

#[tokio::test]
async fn production_collaborators() {
    let (fixture, client, connections) = database().await;
    client.batch_execute(r#"
        INSERT INTO "LiteLLM_UserTable" (user_id,user_email,metadata,model_max_budget) VALUES ('one','ONE@example.com','{"note":"kept"}','{}');
        INSERT INTO "LiteLLM_UserTable" (user_id,user_email) VALUES ('two','two@example.com');
        INSERT INTO "LiteLLM_BudgetTable" (budget_id,created_by,updated_by) VALUES ('org-budget','master','master');
        INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,created_by,updated_by) VALUES ('org','Org','org-budget','master','master');
    "#).await.unwrap();
    let state = application(&fixture);
    Slot::install(&state).await.unwrap();
    let live = Arc::clone(&Slot::composed(&state.auth_key_lookup).unwrap().invalidation);
    let backend = Backend {
        server: Arc::clone(&state),
        stores: routed_stores(&state).unwrap(),
        organizations: organization_members::routes(&state),
        dependencies: Dependencies::from_environment(&state.shared.environment),
    };
    let creation = Creation {
        backend: &backend,
        invalidation: &live,
    };
    verify_collaborators(&creation).await;
    verify_organization_add(&creation, &client).await;
    invalidate_membership(&backend, &live).await;
    drop(client);
    drop(connections);
    fixture.close_async().await.unwrap();
}

async fn verify_organization_add(creation: &Creation<'_>, client: &Client) {
    let master = SecretString::from("master");
    let caller = master_key_admin_auth(
        &hash_token("master"),
        Some(&master),
        LITELLM_PROXY_ADMIN_NAME,
    )
    .unwrap()
    .unwrap();
    creation
        .add_organization(OrganizationCall {
            request: OrganizationMemberAddRequest {
                organization_id: "org".to_owned(),
                member: OneOrMany::One(OrgMember {
                    base: MemberBase {
                        user_id: Some("one".to_owned()),
                        user_email: None,
                    },
                    role: UserRole::InternalUser,
                }),
                max_budget_in_organization: None,
            },
            path: "/user/bulk_new",
            caller: &caller,
        })
        .await
        .unwrap();
    let membership = client
        .query_one(
            r#"SELECT user_role FROM "LiteLLM_OrganizationMembership" WHERE user_id='one' AND organization_id='org'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(membership.get::<_, String>(0), "internal_user");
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
    let zone = dependencies
        .timezone
        .as_ref()
        .unwrap()
        .get("America/New_York")
        .unwrap();
    assert_eq!(zone.iana_name(), Some("America/New_York"));
}

#[test]
fn an_empty_tzdir_uses_the_bundled_database() {
    let environment = BTreeMap::from([("TZDIR".to_owned(), String::new())]);
    let dependencies = Dependencies::from_environment(&environment);
    let zone = dependencies
        .timezone
        .as_ref()
        .unwrap()
        .get("America/New_York")
        .unwrap();
    assert_eq!(zone.iana_name(), Some("America/New_York"));
}

#[test]
fn a_configured_tzdir_is_used() {
    let root = env::temp_dir().join(format!("betterlite-b1222-{}", process::id()));
    let zoneinfo = root.join("zoneinfo");
    create_dir_all(&zoneinfo).unwrap();
    write(zoneinfo.join("Fake"), b"TZif").unwrap();
    let environment = BTreeMap::from([("TZDIR".to_owned(), zoneinfo.display().to_string())]);
    let dependencies = Dependencies::from_environment(&environment);
    let database = dependencies.timezone.as_ref().unwrap();
    database.get("America/New_York").unwrap_err();
    remove_dir_all(&root).unwrap();
}

#[test]
fn an_unreadable_tzdir_is_reported() {
    let environment = BTreeMap::from([("TZDIR".to_owned(), "/nonexistent/zoneinfo".to_owned())]);
    let dependencies = Dependencies::from_environment(&environment);
    let Err(failure) = &dependencies.timezone else {
        panic!("the unreadable TZDIR fell back to the bundled data");
    };
    assert_eq!(failure.directory, "/nonexistent/zoneinfo");
    assert_eq!(
        failure.to_string(),
        "the TZDIR directory /nonexistent/zoneinfo could not be loaded"
    );
    assert!(failure.source().is_some());
}

#[test]
fn injected_clock_and_retry_randomness_are_used() {
    let mut dependencies = Dependencies::from_environment(&BTreeMap::new());
    dependencies.write_clock = Arc::new(FixedClock);
    dependencies.jitter = Arc::new(FixedJitterFactory);
    assert_eq!(
        dependencies.write_clock.now(),
        DateTime::from_timestamp(1_000, 0).unwrap()
    );
    let jitter = dependencies.jitter.create().unwrap();
    assert_eq!(jitter.uniform_nanos(9), 3);
}

#[test]
fn random_seed_failures_keep_their_source() {
    let failure = CollaboratorError::from(LockError::CoordinatorTimeout { seconds: 1 });
    assert_eq!(
        failure.to_string(),
        "key generation could not initialize its random source"
    );
    assert!(failure.source().is_some());
}

struct FixedClock;

impl WriteClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(1_000, 0).unwrap()
    }

    fn instant(&self) -> Instant {
        Instant::now()
    }
}

struct FixedJitter;

impl JitterSource for FixedJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        3
    }
}

struct FixedJitterFactory;

impl JitterFactory for FixedJitterFactory {
    fn create(&self) -> Result<Arc<dyn JitterSource>, LockError> {
        Ok(Arc::new(FixedJitter))
    }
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
