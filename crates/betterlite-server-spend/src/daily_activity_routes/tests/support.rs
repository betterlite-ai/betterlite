#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::daily_activity_contracts::{
    DailyActivityScope, DailyActivityScopeInput, KeyMetadataRow, KeyPage, KeySpendRow,
    SpendLogsWindow,
};
use betterlite_db::daily_activity_repository::DailyActivityRepositoryError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_attribution::history::recovery::SpendLogHistory;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::auth_context::AuthContext;
use rust_decimal::Decimal;
use tower::ServiceExt as _;
use tracing_subscriber::fmt::MakeWriter;

use crate::daily_activity::recovery::window::spend_logs_window;
use crate::daily_activity_common::dependencies::daily_activity_dependencies;
use crate::daily_activity_common::scope::resolved_scope;
use crate::daily_activity_entities::EntityScopeContext;
use crate::daily_activity_entities::resolvers::{
    AGENT_RESOLVER, CUSTOMER_RESOLVER, ORGANIZATION_RESOLVER, TAG_RESOLVER,
};
use crate::daily_activity_entities::testing::{DisabledAgents, user_lookup};
use crate::daily_activity_routes::DailyActivityRouteState;
use crate::daily_activity_routes::repository::{KeyActivityRepository, RepositorySource};
use crate::daily_activity_routes::routes;
use crate::daily_activity_scopes::build::ResolvedScope;
use crate::daily_activity_scopes::query::EntityQuery;
use crate::daily_activity_scopes::resolvers::{
    Entity, EntityScopeResolver, TEAM_RESOLVER, USER_RESOLVER,
};

pub(super) const ADMIN: &str = r#"{"user_id":"root","user_role":"proxy_admin"}"#;
pub(super) const ALICE: &str = r#"{"user_id":"alice","user_role":"internal_user"}"#;
pub(super) const SERVICE_ACCOUNT: &str = r#"{"user_id":null,"user_role":"internal_user"}"#;

pub(super) const USER_KEYS: &str = "/user/daily/activity/aggregated/keys";
pub(super) const USER_MODEL_TOP_KEYS: &str = "/user/daily/activity/aggregated/model_top_keys";
pub(super) const USER_CACHE_LEAKAGE: &str = "/user/daily/activity/aggregated/cache_leakage_keys";
pub(super) const DATES: &str = "start_date=2026-01-01&end_date=2026-01-03";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Call {
    KeyPage {
        scope: DailyActivityScopeInput,
        offset: i64,
        limit: i64,
    },
    ModelTopKeys {
        scope: DailyActivityScopeInput,
        model_group: String,
        by_model_group: bool,
        limit: i64,
    },
    CacheLeakage {
        scope: DailyActivityScopeInput,
        limit: i64,
    },
    Metadata {
        api_keys: BTreeSet<String>,
        window: Option<SpendLogsWindow>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fault {
    Page,
    TopKeys,
    Leakage,
    Metadata,
}

// the repository B3066's handlers see, with every read scripted and every call recorded
pub(super) struct FakeRepository {
    pub(super) page: KeyPage,
    pub(super) top_keys: Vec<KeySpendRow>,
    pub(super) leakage: Vec<KeySpendRow>,
    pub(super) metadata: BTreeMap<String, KeyMetadataRow>,
    pub(super) fault: Option<Fault>,
    calls: Mutex<Vec<Call>>,
}

impl Default for FakeRepository {
    fn default() -> Self {
        Self {
            page: KeyPage {
                rows: Vec::new(),
                total_api_keys: 0,
            },
            top_keys: Vec::new(),
            leakage: Vec::new(),
            metadata: BTreeMap::new(),
            fault: None,
            calls: Mutex::new(Vec::new()),
        }
    }
}

impl FakeRepository {
    fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    fn fail(&self, at: Fault) -> Result<(), DailyActivityRepositoryError> {
        if self.fault == Some(at) {
            return Err(DailyActivityRepositoryError::Limit { maximum: 100 });
        }
        Ok(())
    }

    fn read(
        &self,
        call: Call,
        fault: Fault,
        rows: &[KeySpendRow],
    ) -> Result<Vec<KeySpendRow>, DailyActivityRepositoryError> {
        self.record(call);
        self.fail(fault)?;
        Ok(rows.to_vec())
    }

    pub(super) fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl KeyActivityRepository for FakeRepository {
    async fn key_page(
        &self,
        scope: &DailyActivityScope,
        offset: i64,
        limit: i64,
    ) -> Result<KeyPage, DailyActivityRepositoryError> {
        self.record(Call::KeyPage {
            scope: scope.as_ref().clone(),
            offset,
            limit,
        });
        self.fail(Fault::Page)?;
        Ok(self.page.clone())
    }

    async fn model_top_keys(
        &self,
        scope: &DailyActivityScope,
        model_group: &str,
        by_model_group: bool,
        limit: i64,
    ) -> Result<Vec<KeySpendRow>, DailyActivityRepositoryError> {
        let call = Call::ModelTopKeys {
            scope: scope.as_ref().clone(),
            model_group: model_group.to_owned(),
            by_model_group,
            limit,
        };
        self.read(call, Fault::TopKeys, &self.top_keys)
    }

    async fn cache_leakage_keys(
        &self,
        scope: &DailyActivityScope,
        limit: i64,
    ) -> Result<Vec<KeySpendRow>, DailyActivityRepositoryError> {
        self.read(
            Call::CacheLeakage {
                scope: scope.as_ref().clone(),
                limit,
            },
            Fault::Leakage,
            &self.leakage,
        )
    }

    async fn key_metadata(
        &self,
        api_keys: &BTreeSet<String>,
        window: Option<SpendLogsWindow>,
    ) -> Result<BTreeMap<String, KeyMetadataRow>, DailyActivityRepositoryError> {
        self.record(Call::Metadata {
            api_keys: api_keys.clone(),
            window,
        });
        self.fail(Fault::Metadata)?;
        Ok(self.metadata.clone())
    }
}

pub(super) fn auth(fields: &str) -> UserAPIKeyAuth {
    let JsonData::Object(object) = serde_json::from_str(fields).unwrap() else {
        panic!("the caller fixture must be a JSON object");
    };
    UserAPIKeyAuth::construct(AuthInput::Dict(object)).unwrap()
}

pub(super) fn caller(fields: &str) -> AuthContext {
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","roles":[],"auth_method":"api_key"}"#,
    )
    .unwrap();
    principal.source_key = SourceKey(Some(auth(fields)));
    AuthContext { principal }
}

pub(super) fn lookup() -> UserLookup {
    user_lookup().unwrap()
}

pub(super) fn state(repository: Arc<FakeRepository>) -> DailyActivityRouteState {
    let database = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let users = Arc::new(lookup());
    let mut state = DailyActivityRouteState::new(Some(database), Some(users));
    state.repository = Some(repository);
    state
}

pub(super) fn state_without_database(repository: Arc<FakeRepository>) -> DailyActivityRouteState {
    let users = Arc::new(lookup());
    let mut state = DailyActivityRouteState::new(None, Some(users));
    state.repository = Some(repository);
    state
}

// the production source with a pool-less store, so every read reaches the database handle and fails there
pub(super) fn built_source() -> RepositorySource {
    let database = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));
    let history = Arc::new(SpendLogHistory::default());
    let dependencies = daily_activity_dependencies(Some(&database), history)
        .expect("the pool-less dependencies build");
    RepositorySource::Built(dependencies)
}

pub(super) fn app(
    resolver: &'static EntityScopeResolver,
    state: DailyActivityRouteState,
) -> Router {
    routes(resolver, state, Arc::new(DisabledAgents))
}

pub(super) fn user_app(repository: Arc<FakeRepository>) -> Router {
    app(&USER_RESOLVER, state(repository))
}

pub(super) fn all_resolvers() -> Router {
    let state = state(Arc::new(FakeRepository::default()));
    app(&USER_RESOLVER, state.clone())
        .merge(app(&TEAM_RESOLVER, state.clone()))
        .merge(app(&TAG_RESOLVER, state.clone()))
        .merge(app(&ORGANIZATION_RESOLVER, state.clone()))
        .merge(app(&CUSTOMER_RESOLVER, state.clone()))
        .merge(app(&AGENT_RESOLVER, state))
}

pub(super) fn spend_row(api_key: &str) -> KeySpendRow {
    KeySpendRow {
        api_key: api_key.to_owned(),
        spend: Decimal::new(15, 1),
        prompt_tokens: 10,
        completion_tokens: 20,
        total_tokens: 30,
        api_requests: 40,
        successful_requests: 30,
        failed_requests: 10,
        cache_read_input_tokens: 5,
        cache_creation_input_tokens: 6,
    }
}

pub(super) fn metadata_row(api_key: &str, alias: &str) -> KeyMetadataRow {
    let key_alias = Some(alias.to_owned());
    let team_id = Some(String::from("team-1"));
    KeyMetadataRow {
        api_key: api_key.to_owned(),
        key_alias,
        team_id,
        user_id: Some(String::from("user-1")),
        user_email: Some(String::from("user@example.com")),
        key_exists: true,
        tags: Vec::new(),
    }
}

pub(super) fn window(start: &str, end: &str) -> Option<SpendLogsWindow> {
    spend_logs_window(&BTreeSet::from([start.to_owned(), end.to_owned()]))
}

pub(super) async fn resolved(start: &str, end: &str) -> ResolvedScope {
    let admin_key = auth(ADMIN);
    let users = lookup();
    let context = EntityScopeContext {
        agents: &DisabledAgents,
        auth: &admin_key,
        lookup: &users,
        database: None,
    };
    let query = EntityQuery {
        entity_ids: None,
        exclude_entity_ids: Vec::new(),
        api_key_hash: None,
        start_date: Some(start.to_owned()),
        end_date: Some(end.to_owned()),
        model: None,
        timezone_offset_minutes: None,
        include_current_utc_day: false,
    };
    resolved_scope(Entity::User, &context, &query, false)
        .await
        .unwrap()
}

#[derive(Debug)]
pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) body: String,
}

pub(super) async fn get(router: Router, caller: Option<&AuthContext>, uri: &str) -> Reply {
    let mut request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("the request builds");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    let response = router.oneshot(request).await.expect("the router answers");
    reply_of(response).await
}

pub(super) async fn reply_of(response: Response) -> Reply {
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Reply {
        status,
        body: String::from_utf8(body.to_vec()).expect("the response is UTF-8"),
    }
}

#[derive(Clone, Default)]
pub(super) struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl CapturedLogs {
    pub(super) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }
}

impl Write for CapturedLogs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'writer> MakeWriter<'writer> for CapturedLogs {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

pub(super) fn capture_logs() -> (
    CapturedLogs,
    impl tracing::Subscriber + Send + Sync + 'static,
) {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(logs.clone())
        .finish();
    (logs, subscriber)
}
