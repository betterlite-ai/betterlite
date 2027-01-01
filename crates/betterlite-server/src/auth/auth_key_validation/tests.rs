#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::get;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_identity::roles::Role;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_user_lookup::cache::{UserCache, UserCacheError};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::auth_user_lookup::ports::{
    BudgetResetCalculator, DefaultTeamEnrollment, NoDefaultTeams, PortError,
};
use betterlite_auth::auth_user_lookup::rows::UserCreateData;
use betterlite_auth::auth_user_lookup::store::{UserStore, UserStoreResult};
use betterlite_auth::current_spend::{SpendQuery, WindowDescriptors};
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_user_writes::hash::{hash_token, hash_token_if_needed};
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::auth::auth_context_sources::key_lookup_stage_input;
use crate::auth::auth_identity::{AuthBackend, dispatch};
use crate::auth::auth_key_lookup::ConfiguredMasterKey;
use crate::auth::prefetch_stage;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::auth_key_validation::{Installed, Slot as ValidationSlot};

use super::adapters::Ports;

const MASTER_KEY: &str = "secret-master-key";
const PRESENTED: &str = "sk-virtual-key";
const USER_ID: &str = "u1";
const CHAT_ROUTE: &str = "/v1/chat/completions";

struct ScriptedResolver {
    token: UserAPIKeyAuth,
    calls: Mutex<Vec<String>>,
}

impl ScriptedResolver {
    fn new(token: UserAPIKeyAuth) -> Self {
        Self {
            token,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl MasterKeyResolver for ScriptedResolver {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(hashed_token.to_owned());
        Ok(self.token.clone())
    }
}

fn virtual_token() -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"api_key":"sk-virtual-key","user_role":"proxy_admin"}"#)
            .expect("the token fields decode");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the token constructs")
}

fn config_without_database() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

fn config_with_database() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings:\n  master_key: secret-master-key\n  database_url: postgresql://user:pass@localhost:5432/betterlite\n",
    )
    .expect("the test config loads")
}

fn signed_request() -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(CHAT_ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {PRESENTED}"))
        .body(Body::empty())
        .expect("the request builds")
}

#[tokio::test]
async fn stage_is_registered() {
    let state = state_for(&config_with_database());
    let resolver = Arc::new(ScriptedResolver::new(virtual_token()));
    *state
        .master_database_auth
        .resolver
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::<ScriptedResolver>::clone(&resolver));
    let master = SecretString::from(MASTER_KEY.to_owned());
    let mut request = signed_request();
    request.extensions_mut().insert(Arc::clone(&state));
    request
        .extensions_mut()
        .insert(ConfiguredMasterKey(master.clone()));
    let Ok(staged) = prefetch_stage(key_lookup_stage_input(&request)).await else {
        panic!("the installed master_and_database stage forwards an uncached virtual key");
    };
    let Ok(context) = dispatch(AuthBackend::AuthKeyLookup, &staged, &master) else {
        panic!("the real server constructor dispatches to the production validation stage");
    };
    assert_eq!(context.principal.subject, hash_token_if_needed(PRESENTED));
    assert_eq!(context.principal.roles, vec![Role::PlatformAdmin]);
    assert_eq!(resolver.calls(), vec![hash_token(PRESENTED)]);
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

#[tokio::test]
async fn failure_stops_downstream() {
    let state = state_for(&config_without_database());
    let resolver = Arc::new(ScriptedResolver::new(virtual_token()));
    *state
        .master_database_auth
        .resolver
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(Arc::<ScriptedResolver>::clone(&resolver));
    let reached = Arc::new(AtomicBool::new(false));
    let mut request = signed_request();
    request.extensions_mut().insert(Arc::clone(&reached));
    let application = routes::tests::router(
        state,
        Router::new().route(CHAT_ROUTE, get(mark_called)),
        Router::new(),
    );
    let response = application
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let body = String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8");
    assert_eq!(
        body,
        r#"{"error":{"message":"No connected db.","type":"no_db_connection","param":null,"code":"400"}}"#
    );
    assert!(!reached.load(Ordering::Acquire));
    assert!(resolver.calls().is_empty());
}

fn config_with_ttl(ttl: Option<&str>) -> Config {
    let mut lookup = BTreeMap::new();
    if let Some(expiry) = ttl {
        lookup.insert("DEFAULT_IN_MEMORY_TTL".to_owned(), expiry.to_owned());
    }
    ConfigLoader { lookup }
        .load(
            "general_settings:\n  master_key: secret-master-key\n  database_url: postgresql://user:pass@localhost:5432/betterlite\n",
        )
        .expect("the test config loads")
}

struct EmptyCache;

#[async_trait]
impl UserCache for EmptyCache {
    async fn read(&self, _key: &str) -> Result<Option<LiteLLMUserTable>, UserCacheError> {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _user: &LiteLLMUserTable,
        _ttl: f64,
    ) -> Result<(), UserCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0
    }
}

struct NoReset;

impl BudgetResetCalculator for NoReset {
    fn reset_time(&self, _budget_duration: &str) -> Result<Timestamp, PortError> {
        Err(PortError::new("the user is never created"))
    }
}

// The user row starts absent and the test creates it between the two lookups, as a live database would.
#[derive(Default)]
struct ScriptedUsers {
    row: Mutex<Option<JsonData>>,
}

impl ScriptedUsers {
    fn create_row(&self) {
        let row = JsonData::Object(BTreeMap::from([(
            "user_id".to_owned(),
            JsonData::String(USER_ID.to_owned()),
        )]));
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(row);
    }
}

#[async_trait]
impl UserStore for ScriptedUsers {
    async fn find_by_id(
        &self,
        _user_id: &str,
        _use_writer: bool,
    ) -> UserStoreResult<Option<JsonData>> {
        let row = self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(row)
    }

    async fn find_by_sso_id(&self, _sso_user_id: &str) -> UserStoreResult<Option<JsonData>> {
        Ok(None)
    }

    async fn find_by_email(&self, _email: &str) -> UserStoreResult<Option<JsonData>> {
        Ok(None)
    }

    async fn create(&self, _data: UserCreateData) -> UserStoreResult<JsonData> {
        Ok(JsonData::Null)
    }

    async fn update_sso_user_id(&self, _user_id: &str, _sso_user_id: &str) -> UserStoreResult<()> {
        Ok(())
    }

    async fn backfill_null_email(&self, _user_id: &str, _email: &str) -> UserStoreResult<()> {
        Ok(())
    }

    async fn reread_for_backfill(
        &self,
        _user_id: &str,
    ) -> UserStoreResult<Option<LiteLLMUserTable>> {
        Ok(None)
    }
}

fn lookup_with(store: Arc<ScriptedUsers>, expiry: i64) -> UserLookup {
    let cache: Arc<dyn UserCache> = Arc::new(EmptyCache);
    let stored: Arc<dyn UserStore> = store;
    let enrollment: Arc<dyn DefaultTeamEnrollment> = Arc::new(NoDefaultTeams);
    UserLookup {
        cache,
        store: Some(stored),
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        db_cache_expiry: expiry,
        budget_reset: Arc::new(NoReset),
        enrollment,
        tasks: TaskTracker::new(),
        defaults: None,
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds")),
    }
}

fn lookup_request() -> UserLookupRequest<'static> {
    UserLookupRequest {
        user_id: Some(USER_ID),
        sso_user_id: None,
        user_email: None,
        user_id_upsert: false,
        check_db_only: None,
    }
}

// The slot's expiry is the config's DEFAULT_IN_MEMORY_TTL; TTL 0 re-reads the row a miss hid, the default 5 does not.
async fn second_read_sees_created_user(ttl: Option<&str>, expected_expiry: i64) -> bool {
    let config = config_with_ttl(ttl);
    let state = state_for(&config);
    let slot = ValidationSlot::new(&config, &state.shared);
    assert_eq!(slot.db_cache_expiry, expected_expiry);
    let store = Arc::new(ScriptedUsers::default());
    let lookup = lookup_with(Arc::clone(&store), slot.db_cache_expiry);
    let Err(_missing) = lookup.get_user_object(lookup_request()).await else {
        panic!("the user is absent on the first read");
    };
    store.create_row();
    lookup.get_user_object(lookup_request()).await.is_ok()
}

#[tokio::test]
async fn user_lookup_config_expiry() {
    assert!(
        second_read_sees_created_user(Some("0"), 0).await,
        "DEFAULT_IN_MEMORY_TTL=0 re-reads the database after a miss"
    );
    assert!(
        !second_read_sees_created_user(None, 5).await,
        "the default expiry keeps the absent marker for five seconds"
    );
}

#[tokio::test]
async fn unwired_ports_preserve_defaults() {
    let state = state_for(&config_without_database());
    let ports = Ports::new();
    let deps = super::dependencies(&state.auth_key_validation, &ports, None);
    assert!(deps.access.is_none());
    assert!(deps.key_budget.is_none());
    assert!(deps.user_model_budget.is_none());
    assert!(deps.end_user_model_budget.is_some());
    assert_eq!(deps.durations.seconds("1d", Utc::now()), None);
    assert_eq!(
        deps.models
            .model(&JsonObject::new(), CHAT_ROUTE, None)
            .unwrap(),
        None
    );
    assert!(
        !deps
            .zero_cost
            .is_zero(&RequestedModels::One("m".to_owned()))
    );
    let query = SpendQuery {
        counter_key: "spend:key:test",
        fallback_spend: Decimal::ZERO,
        max_budget: Some(Decimal::ONE),
        window: WindowDescriptors {
            entity_type: None,
            entity_id: None,
            duration: None,
            start: None,
        },
        fallback_authoritative: false,
    };
    let error = deps.spend.read_spend(&query).await.unwrap_err();
    assert!(error.to_string().contains("spend:key:test"));
}

#[tokio::test]
async fn built_user_lookup_keeps_ports() {
    let state = state_for(&config_with_database());
    let tasks = TaskTracker::new();
    tasks.close();
    let lookup = state
        .auth_key_validation
        .user_lookup(&state, Some(&tasks))
        .unwrap();
    assert!(lookup.tasks.is_closed());
    assert!(lookup.store.is_some());
    assert_eq!(lookup.db_cache_expiry, 5_i64);
    assert!(lookup.cache.read(USER_ID).await.unwrap().is_none());
    assert_eq!(lookup.cache.management_ttl().to_bits(), 0.0_f64.to_bits());
    assert_eq!(
        lookup
            .budget_reset
            .reset_time("1d")
            .unwrap_err()
            .to_string(),
        "the budget reset time is not wired yet"
    );
    let reused = state.auth_key_validation.user_lookup(&state, None).unwrap();
    assert!(Arc::ptr_eq(&lookup, &reused));
    let replacement = Arc::new(lookup_with(Arc::new(ScriptedUsers::default()), 0));
    *state
        .auth_key_validation
        .users
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Installed::Ready(Arc::clone(&replacement));
    let installed = state.auth_key_validation.user_lookup(&state, None).unwrap();
    assert!(Arc::ptr_eq(&replacement, &installed));
}

// budget_throttle_percentage reads the module attribute per request, so a stored percentage reaches the next validation
#[test]
fn db_override_budget_exceeded_throttle_percentage() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings:\n  master_key: secret-master-key\nlitellm_settings:\n  budget_exceeded_throttle_percentage: 0.25\n",
    )
    .expect("the test config loads");
    let state = state_for(&config);
    let ports = Ports::new();
    let configured = super::dependencies(&state.auth_key_validation, &ports, None).throttle_pct;
    assert_eq!(configured, Some(0.25_f64));
    state.shared.config_sync.runtime_overrides.set(
        "budget_exceeded_throttle_percentage",
        JsonValue::from(0.5_f64),
    );
    let stored = super::dependencies(&state.auth_key_validation, &ports, None).throttle_pct;
    assert_eq!(stored, Some(0.5_f64));
}
