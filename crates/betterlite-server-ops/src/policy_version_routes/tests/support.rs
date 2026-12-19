#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::policy_versions::PolicyVersions;
use betterlite_db::policy_versions::fixtures::database::TestPolicyTables;
use betterlite_db::policy_versions::fixtures::rows::{SEED_NOW, SEED_START};
use betterlite_policy::records::JsonObject;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_policy::row_adapter::{PolicyTable as _, PolicyTableSource as _};
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{GenericClient as _, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use crate::policy_version_routes::routes::{PolicyVersionRoutesState, routes};
use betterlite_server_base::auth_context::AuthContext;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Harness {
    fixture: PostgresFixture,
    pub(super) tables: TestPolicyTables,
    pub(super) registry: Arc<Mutex<PolicyRegistry>>,
}

impl Harness {
    pub(super) async fn start() -> Self {
        let url = Environment::parse_from(["policy-version-route-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the catalogs are UTF-8");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(2)
            .build()
            .expect("the fixture pool builds");
        Self {
            fixture,
            tables: TestPolicyTables { pool },
            registry: Arc::new(Mutex::new(PolicyRegistry::default())),
        }
    }

    pub(super) fn router(&self) -> Router {
        routes(PolicyVersionRoutesState::new(Some(PolicyVersions {
            client: self.tables.clone(),
            registry: Arc::clone(&self.registry),
            now: fixed_now,
        })))
    }

    pub(super) async fn insert(&self, fields: JsonObject) {
        let inserted = self
            .tables
            .policy_table()
            .create(fields)
            .await
            .expect("the seed row inserts");
        assert!(!inserted.policy_id.is_empty());
    }

    pub(super) async fn drop_policy_table(&self) {
        let client = self.tables.pool.get().await.expect("a fixture connection");
        client
            .batch_execute(r#"DROP TABLE "LiteLLM_PolicyTable""#)
            .await
            .expect("the policy table drops");
    }

    pub(super) async fn close(self) {
        self.tables.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

pub(super) fn empty_router() -> Router {
    routes(PolicyVersionRoutesState::<TestPolicyTables>::new(None))
}

pub(super) fn fixed_now() -> DateTime<Utc> {
    SEED_NOW.parse().expect("the fixed clock parses")
}

pub(super) fn start() -> DateTime<Utc> {
    SEED_START.parse().expect("the seed date parses")
}

pub(super) fn caller(user_id: &str) -> AuthContext {
    let mut fields = BTreeMap::new();
    fields.insert(
        String::from("user_id"),
        JsonData::String(user_id.to_owned()),
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("a key record");
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: String::from("key-owner"),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) body: Vec<u8>,
}

impl Reply {
    pub(super) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).expect("the response body decodes")
    }

    pub(super) fn detail(&self) -> String {
        self.json::<DetailBody>().detail
    }

    pub(super) fn validation(&self) -> Vec<ValidationIssue> {
        self.json::<ValidationBody>().detail
    }
}

#[derive(Deserialize)]
struct DetailBody {
    detail: String,
}

#[derive(Deserialize)]
struct ValidationBody {
    detail: Vec<ValidationIssue>,
}

#[derive(Deserialize)]
pub(super) struct ValidationIssue {
    #[serde(rename = "type")]
    pub(super) kind: String,
    pub(super) loc: Vec<String>,
    pub(super) msg: String,
}

pub(super) async fn send(
    router: Router,
    method: Method,
    uri: &str,
    caller: Option<&AuthContext>,
    body: Option<&str>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    let mut request = builder
        .body(body.map_or_else(Body::empty, |text| Body::from(text.to_owned())))
        .expect("the request builds");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = router.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Reply {
        status,
        body: bytes.to_vec(),
    }
}
