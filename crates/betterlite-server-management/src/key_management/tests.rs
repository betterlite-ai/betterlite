#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::ParentOtelSpan;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::key_access::KeyGeneration;
use betterlite_config::sections::org_admin_keys::Settings as OrgAdminKeySettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_base::key_fields::values::Amount as KeyAmount;
use betterlite_server_base::management_guards::amounts::Amount as GuardAmount;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use tempfile::TempDir;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use crate::key_access::service_account::TeamDirectory;
use crate::key_patch_fields::soft_budget::MAX_BUDGET;
use crate::key_patch_fields::soft_budget::validate_budget;
use crate::key_policy_fields::hooks::DEFAULT_DENIAL;
use crate::org_admin_keys::KEY_GENERATION_DISABLED;
use crate::python_hooks::PythonHooks;
use crate::python_hooks::slots::{HookSlot, LoadedHook};

use super::caller::KeyCaller;
use super::effects::KeyManagementEffects;
use super::error::{CaughtFailure, DetailValue};
use super::flow::{
    DATABASE_MESSAGE, KeyManagementSettings, generate_key, generate_service_account_key,
    guard_amount,
};
use super::hooks::GENERATE_NOT_COROUTINE;

const HOOKS: &str = r#"
def sync_hook(data):
    return {}

async def allow_hook(data):
    return {}

async def deny_hook(data):
    return {"decision": False}

async def deny_custom(data):
    return {"decision": False, "message": "no keys"}

async def bad_decision(data):
    return {"decision": "yes"}

async def bad_message(data):
    return {"decision": False, "message": 5}

async def not_mapping(data):
    return [1]

async def sees_service(data):
    metadata = data.get("metadata") or {}
    return {"decision": False, "message": "{}|{}".format(metadata.get("service_account_id"), data.get("user_id"))}
"#;

const ALLOWED_ROUTES: &str = "Only proxy admins can set `allowed_routes` on a key. Use `key_type` to pick a preset route bucket instead.";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).expect("the captured log lines are UTF-8")
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Captured {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

fn capture(level: Level) -> (Captured, DefaultGuard) {
    let buffer = Captured::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(level)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

struct HookWorkspace {
    _directory: TempDir,
    service: PythonHooks,
}

async fn hook_workspace() -> HookWorkspace {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("b055_hooks.py"), HOOKS).unwrap();
    let config = directory.path().join("config.yaml");
    fs::write(&config, b"model_list: []\n").unwrap();
    let service = PythonHooks::new(Some(config));
    HookWorkspace {
        _directory: directory,
        service,
    }
}

async fn load(workspace: &HookWorkspace, name: &str) -> LoadedHook {
    workspace
        .service
        .load_hook(HookSlot::CustomKeyGenerate, &format!("b055_hooks.{name}"))
        .await
        .unwrap()
}

#[derive(Clone, Debug)]
struct GeneratedCall {
    team: Option<LiteLLMTeamTableCachedObj>,
    changed_by: Option<String>,
    user_id: Option<Option<String>>,
}

struct Fake {
    database: bool,
    team: Mutex<Option<Result<LiteLLMTeamTableCachedObj, TeamLookupError>>>,
    team_failure: Mutex<Option<CaughtFailure>>,
    project_failure: Mutex<Option<CaughtFailure>>,
    generation: Mutex<Option<Result<GenerateKeyResponse, CaughtFailure>>>,
    log: Mutex<Vec<String>>,
    lookups: Mutex<Vec<(String, Option<ParentOtelSpan>)>>,
    generated_with: Mutex<Vec<GeneratedCall>>,
    mapped: Mutex<Vec<CaughtFailure>>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            database: true,
            team: Mutex::new(None),
            team_failure: Mutex::new(None),
            project_failure: Mutex::new(None),
            generation: Mutex::new(None),
            log: Mutex::new(Vec::new()),
            lookups: Mutex::new(Vec::new()),
            generated_with: Mutex::new(Vec::new()),
            mapped: Mutex::new(Vec::new()),
        }
    }
}

impl Fake {
    fn with_team(self, team: LiteLLMTeamTableCachedObj) -> Self {
        *self.team.lock().unwrap() = Some(Ok(team));
        self
    }

    fn failing_lookup(self) -> Self {
        *self.team.lock().unwrap() = Some(Err(TeamLookupError::TeamNotFound {
            team_id: "team-1".to_owned(),
        }));
        self
    }

    fn failing_team_limits(self, failure: CaughtFailure) -> Self {
        *self.team_failure.lock().unwrap() = Some(failure);
        self
    }

    fn with_generation(self, response: GenerateKeyResponse) -> Self {
        *self.generation.lock().unwrap() = Some(Ok(response));
        self
    }

    fn failing_generation(self, failure: CaughtFailure) -> Self {
        *self.generation.lock().unwrap() = Some(Err(failure));
        self
    }

    fn record(&self, step: String) {
        self.log.lock().unwrap().push(step);
    }

    fn steps(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    fn mapped(&self) -> Vec<CaughtFailure> {
        self.mapped.lock().unwrap().clone()
    }

    fn calls(&self) -> Vec<GeneratedCall> {
        self.generated_with.lock().unwrap().clone()
    }
}

#[async_trait]
impl KeyManagementEffects for Fake {
    fn has_database(&self) -> bool {
        self.database
    }

    async fn lookup_team(
        &self,
        team_id: &str,
        parent_otel_span: Option<&ParentOtelSpan>,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        self.record(format!("team_lookup:{team_id}"));
        self.lookups
            .lock()
            .unwrap()
            .push((team_id.to_owned(), parent_otel_span.cloned()));
        self.team
            .lock()
            .unwrap()
            .take()
            .expect("a scripted team lookup")
    }

    async fn team_limits(
        &self,
        _team: &LiteLLMTeamTableCachedObj,
        _data: &GenerateKeyRequest,
    ) -> Result<(), CaughtFailure> {
        self.record("team_limits".to_owned());
        match self.team_failure.lock().unwrap().take() {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }

    async fn project_limits(
        &self,
        project_id: &str,
        _data: &GenerateKeyRequest,
    ) -> Result<(), CaughtFailure> {
        self.record(format!("project_limits:{project_id}"));
        match self.project_failure.lock().unwrap().take() {
            Some(failure) => Err(failure),
            None => Ok(()),
        }
    }

    async fn generate(
        &self,
        data: &GenerateKeyRequest,
        team: Option<&LiteLLMTeamTableCachedObj>,
        changed_by: Option<&str>,
    ) -> Result<GenerateKeyResponse, CaughtFailure> {
        self.record("generate".to_owned());
        self.generated_with.lock().unwrap().push(GeneratedCall {
            team: team.cloned(),
            changed_by: changed_by.map(str::to_owned),
            user_id: data.base.base.user_id.clone(),
        });
        self.generation
            .lock()
            .unwrap()
            .take()
            .expect("a scripted generation")
    }

    fn handle_exception(&self, failure: CaughtFailure) -> ProxyException {
        self.mapped.lock().unwrap().push(failure.clone());
        ProxyException::new(ProxyExceptionInit {
            message: failure.message(),
            error_type: "internal_server_error".to_owned(),
            param: None,
            code: ExceptionCode::Status(500),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })
    }
}

struct Teams {
    exists: bool,
}

#[async_trait]
impl TeamDirectory for Teams {
    async fn team_exists(&self, _team_id: &str) -> Result<bool, TeamQueryError> {
        Ok(self.exists)
    }
}

fn request(text: &str) -> GenerateKeyRequest {
    let json: JsonData = serde_json::from_str(text).expect("request JSON");
    GenerateKeyRequest::read(&TypedValue { json }).expect("typed request")
}

fn generated(key: &str) -> GenerateKeyResponse {
    let json = JsonData::Object(BTreeMap::from([(
        "key".to_owned(),
        JsonData::String(key.to_owned()),
    )]));
    GenerateKeyResponse::read(&TypedValue { json }).expect("a generated key")
}

fn team(text: &str) -> LiteLLMTeamTableCachedObj {
    serde_json::from_str(text).expect("a team row")
}

fn principal(admin: bool) -> Principal {
    let text = if admin {
        r#"{"principal_type":"human","subject":"admin","roles":["platform_admin"],"auth_method":"api_key"}"#
    } else {
        r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#
    };
    serde_json::from_str(text).expect("a principal")
}

fn caller(role: Option<UserRole>, user_id: Option<&str>) -> KeyCaller {
    KeyCaller {
        user_id: user_id.map(str::to_owned),
        user_role: role,
        team_id: None,
        team_service_account: false,
        is_session_token: false,
        is_ui_session_team_key: false,
        parent_otel_span: None,
    }
}

async fn normal(
    fake: &Fake,
    data: &mut GenerateKeyRequest,
    caller: &KeyCaller,
    principal: &Principal,
    hook: Option<&LoadedHook>,
) -> Result<GenerateKeyResponse, ProxyException> {
    normal_with(fake, data, caller, principal, hook, None).await
}

async fn normal_with(
    fake: &Fake,
    data: &mut GenerateKeyRequest,
    caller: &KeyCaller,
    principal: &Principal,
    hook: Option<&LoadedHook>,
    changed_by: Option<&str>,
) -> Result<GenerateKeyResponse, ProxyException> {
    let org_admin = OrgAdminKeySettings::default();
    let key_generation = KeyGeneration::default();
    let settings = KeyManagementSettings {
        org_admin: &org_admin,
        key_generation: &key_generation,
        hook,
    };
    generate_key(fake, data, caller, principal, &settings, changed_by).await
}

async fn service(
    fake: &Fake,
    teams: Option<&dyn TeamDirectory>,
    data: &mut GenerateKeyRequest,
    caller: &KeyCaller,
    principal: &Principal,
    hook: Option<&LoadedHook>,
) -> Result<GenerateKeyResponse, CaughtFailure> {
    service_with(fake, teams, data, caller, principal, hook, None).await
}

async fn service_with(
    fake: &Fake,
    teams: Option<&dyn TeamDirectory>,
    data: &mut GenerateKeyRequest,
    caller: &KeyCaller,
    principal: &Principal,
    hook: Option<&LoadedHook>,
    changed_by: Option<&str>,
) -> Result<GenerateKeyResponse, CaughtFailure> {
    let org_admin = OrgAdminKeySettings::default();
    let key_generation = KeyGeneration::default();
    let settings = KeyManagementSettings {
        org_admin: &org_admin,
        key_generation: &key_generation,
        hook,
    };
    generate_service_account_key(fake, teams, data, caller, principal, &settings, changed_by).await
}

fn http(failure: &CaughtFailure) -> (u16, &DetailValue) {
    match failure {
        CaughtFailure::Http { status, detail } => (*status, detail),
        other => panic!("expected an HTTPException, got {other:?}"),
    }
}

fn admin() -> KeyCaller {
    caller(Some(UserRole::ProxyAdmin), Some("admin"))
}

fn member(user_id: &str) -> KeyCaller {
    KeyCaller {
        team_id: Some("team-1".to_owned()),
        ..caller(Some(UserRole::InternalUser), Some(user_id))
    }
}

#[tokio::test]
async fn no_database500_both_routes() {
    let fake = Fake {
        database: false,
        ..Fake::default()
    };
    let mut data = request("{}");
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap_err();
    assert_eq!(error.message, DATABASE_MESSAGE);
    let mapped = fake.mapped();
    assert_eq!(mapped.len(), 1);
    let (status, detail) = http(&mapped[0]);
    assert_eq!(status, 500);
    assert_eq!(detail, &DetailValue::Error(DATABASE_MESSAGE.to_owned()));
    assert!(fake.steps().is_empty());

    let fake = Fake {
        database: false,
        ..Fake::default()
    };
    let mut data = request("{}");
    let failure = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap_err();
    let (status, detail) = http(&failure);
    assert_eq!(status, 500);
    assert_eq!(detail, &DetailValue::Error(DATABASE_MESSAGE.to_owned()));
    assert!(fake.steps().is_empty());
}

#[tokio::test]
async fn org_scope_before_hook() {
    let workspace = hook_workspace().await;
    let hook = load(&workspace, "sync_hook").await;
    let org_admin = OrgAdminKeySettings {
        key_generation_disabled: true,
    };
    let key_generation = KeyGeneration::default();
    let settings = KeyManagementSettings {
        org_admin: &org_admin,
        key_generation: &key_generation,
        hook: Some(&hook),
    };
    let fake = Fake::default().with_generation(generated("sk-1"));
    let mut data = request("{}");
    let error = generate_key(
        &fake,
        &mut data,
        &admin(),
        &principal(true),
        &settings,
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, KEY_GENERATION_DISABLED);
    let (status, detail) = http(&fake.mapped()[0]);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        &DetailValue::Error(KEY_GENERATION_DISABLED.to_owned())
    );
    assert!(fake.steps().is_empty());

    let mut data = request("{}");
    let failure = generate_service_account_key(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        &settings,
        None,
    )
    .await
    .unwrap_err();
    let (status, detail) = http(&failure);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        &DetailValue::Error(KEY_GENERATION_DISABLED.to_owned())
    );
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn normal_max_budget_null_zero_negative_nonfinite() {
    let fake = Fake::default().with_generation(generated("sk-null"));
    let mut data = request(r#"{"max_budget": null}"#);
    let response = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(
        response
            .response
            .key
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .expose_secret(),
        "sk-null"
    );

    let fake = Fake::default().with_generation(generated("sk-zero"));
    let mut data = request(r#"{"max_budget": 0}"#);
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();

    let fake = Fake::default();
    let mut data = request(r#"{"max_budget": -1}"#);
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "max_budget must be a non-negative finite number. Received: -1"
    );
    let (status, detail) = http(&fake.mapped()[0]);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        &DetailValue::Error(
            "max_budget must be a non-negative finite number. Received: -1".to_owned()
        )
    );
    assert!(fake.steps().is_empty());

    let nan = validate_budget(MAX_BUDGET, Some(GuardAmount::Nan)).unwrap_err();
    assert_eq!(
        CaughtFailure::from(nan),
        CaughtFailure::http(
            400,
            DetailValue::Error(
                "max_budget must be a non-negative finite number. Received: nan".to_owned()
            )
        )
    );
    let infinite = validate_budget(MAX_BUDGET, Some(GuardAmount::PositiveInfinity)).unwrap_err();
    assert_eq!(
        CaughtFailure::from(infinite),
        CaughtFailure::http(
            400,
            DetailValue::Error(
                "max_budget must be a non-negative finite number. Received: inf".to_owned()
            )
        )
    );
    let absent = request("{}");
    assert_eq!(guard_amount(absent.base.base.max_budget.as_ref()), None);
}

#[tokio::test]
async fn soft_budget_before_custom_hook() {
    let workspace = hook_workspace().await;
    let hook = load(&workspace, "sync_hook").await;
    let fake = Fake::default();
    let mut data = request(r#"{"soft_budget": -5}"#);
    let error = normal(&fake, &mut data, &admin(), &principal(true), Some(&hook))
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "soft_budget must be a non-negative finite number. Received: -5"
    );
    let (status, detail) = http(&fake.mapped()[0]);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        &DetailValue::Error(
            "soft_budget must be a non-negative finite number. Received: -5".to_owned()
        )
    );
    assert!(fake.steps().is_empty());

    let fake = Fake::default();
    let mut data = request(r#"{"team_id":"team-1","soft_budget": -5}"#);
    let failure = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        Some(&hook),
    )
    .await
    .unwrap_err();
    assert_eq!(
        failure,
        CaughtFailure::failure("ValueError", GENERATE_NOT_COROUTINE.to_owned())
    );
    assert!(fake.mapped().is_empty());
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn hook_absent_async_sync_and_malformed_result() {
    let workspace = hook_workspace().await;

    let fake = Fake::default().with_generation(generated("sk-absent"));
    let mut data = request("{}");
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();

    let sync = load(&workspace, "sync_hook").await;
    let fake = Fake::default();
    let mut data = request("{}");
    let error = normal(&fake, &mut data, &admin(), &principal(true), Some(&sync))
        .await
        .unwrap_err();
    assert_eq!(error.message, GENERATE_NOT_COROUTINE);
    assert_eq!(
        fake.mapped()[0],
        CaughtFailure::failure("ValueError", GENERATE_NOT_COROUTINE.to_owned())
    );

    let allow = load(&workspace, "allow_hook").await;
    let fake = Fake::default().with_generation(generated("sk-allow"));
    let mut data = request("{}");
    normal(&fake, &mut data, &admin(), &principal(true), Some(&allow))
        .await
        .unwrap();
    assert_eq!(fake.calls().len(), 1);

    let malformed = load(&workspace, "not_mapping").await;
    let fake = Fake::default();
    let mut data = request("{}");
    let error = normal(
        &fake,
        &mut data,
        &admin(),
        &principal(true),
        Some(&malformed),
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.message,
        "the custom key hook returned a value that is not a mapping"
    );
    assert_eq!(
        fake.mapped()[0],
        CaughtFailure::failure(
            "Exception",
            "the custom key hook returned a value that is not a mapping".to_owned()
        )
    );

    let bad_message = load(&workspace, "bad_message").await;
    let fake = Fake::default();
    let mut data = request("{}");
    let error = normal(
        &fake,
        &mut data,
        &admin(),
        &principal(true),
        Some(&bad_message),
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, "message must be a string");
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn hook_decision_falsey_and_default_message() {
    let workspace = hook_workspace().await;

    let deny = load(&workspace, "deny_hook").await;
    let fake = Fake::default();
    let mut data = request("{}");
    let error = normal(&fake, &mut data, &admin(), &principal(true), Some(&deny))
        .await
        .unwrap_err();
    assert_eq!(error.message, DEFAULT_DENIAL);
    let (status, detail) = http(&fake.mapped()[0]);
    assert_eq!(status, 403);
    assert_eq!(detail, &DetailValue::Text(DEFAULT_DENIAL.to_owned()));

    let deny_custom = load(&workspace, "deny_custom").await;
    let fake = Fake::default();
    let mut data = request("{}");
    let failure = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        Some(&deny_custom),
    )
    .await
    .unwrap_err();
    let (status, detail) = http(&failure);
    assert_eq!(status, 403);
    assert_eq!(detail, &DetailValue::Text("no keys".to_owned()));

    let bad = load(&workspace, "bad_decision").await;
    let fake = Fake::default();
    let mut data = request("{}");
    let error = normal(&fake, &mut data, &admin(), &principal(true), Some(&bad))
        .await
        .unwrap_err();
    assert_eq!(error.message, "decision must be a boolean");
    assert_eq!(
        fake.mapped()[0],
        CaughtFailure::failure("Exception", "decision must be a boolean".to_owned())
    );
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn allowed_routes_presence_before_passthrough() {
    let fake = Fake::default();
    let mut data = request(
        r#"{"allowed_routes":["/chat/completions"],"allowed_passthrough_routes":["/v1/messages"]}"#,
    );
    let error = normal(
        &fake,
        &mut data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, ALLOWED_ROUTES);
    let (status, detail) = http(&fake.mapped()[0]);
    assert_eq!(status, 403);
    assert_eq!(detail, &DetailValue::Error(ALLOWED_ROUTES.to_owned()));

    let fake = Fake::default();
    let mut data = request(r#"{"allowed_routes": null}"#);
    let error = normal(
        &fake,
        &mut data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(error.message, ALLOWED_ROUTES);

    let fake = Fake::default().with_generation(generated("sk-admin"));
    let mut data = request(r#"{"allowed_routes":["/chat/completions"]}"#);
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();

    let fake = Fake::default();
    let mut data = request(r#"{"metadata":{"allowed_passthrough_routes":true}}"#);
    let error = normal(
        &fake,
        &mut data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.message,
        "Only proxy admins can set `metadata.allowed_passthrough_routes` on a key."
    );
    let (status, detail) = http(&fake.mapped()[0]);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        &DetailValue::Error(
            "Only proxy admins can set `metadata.allowed_passthrough_routes` on a key.".to_owned()
        )
    );

    let fake = Fake::default();
    let mut data = request(r#"{"allowed_passthrough_routes":["/v1/messages"]}"#);
    let error = normal(
        &fake,
        &mut data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.message,
        "Only proxy admins can set `allowed_passthrough_routes` on a key."
    );
    assert!(fake.steps().is_empty());
}

#[tokio::test]
async fn nonadmin_owner_autoassign_warning() {
    let (logs, _guard) = capture(Level::WARN);
    let fake = Fake::default().with_generation(generated("sk-owned"));
    let mut data = request(r#"{"models":["gpt-4"]}"#);
    normal(
        &fake,
        &mut data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .unwrap();
    assert_eq!(data.base.base.user_id, Some(Some("caller".to_owned())));
    assert!(logs.contents().contains("auto-assigning user_id"));

    let logs = capture(Level::WARN);
    let fake = Fake::default().with_generation(generated("sk-admin"));
    let mut data = request(r#"{"models":["gpt-4"]}"#);
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(data.base.base.user_id, None);
    assert!(!logs.0.contents().contains("auto-assigning user_id"));

    let fake = Fake::default().with_generation(generated("sk-null"));
    let mut data = request("{}");
    normal(
        &fake,
        &mut data,
        &caller(None, None),
        &principal(false),
        None,
    )
    .await
    .unwrap();
    assert_eq!(data.base.base.user_id, Some(None));
}

#[tokio::test]
async fn writer_team_lookup_parent_span_and_debug_failure() {
    let (logs, _guard) = capture(Level::DEBUG);
    let mut lookup_caller = caller(Some(UserRole::InternalUser), Some("member-1"));
    lookup_caller.parent_otel_span =
        Some(ParentOtelSpan::Json(JsonData::String("span-1".to_owned())));
    let fake = Fake::default().failing_lookup();
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let error = normal(&fake, &mut data, &lookup_caller, &principal(false), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "Team not found for team_id=team-1. Non-admin users cannot create keys for non-existent teams."
    );
    let lookups = fake.lookups.lock().unwrap().clone();
    assert_eq!(lookups.len(), 1);
    assert_eq!(lookups[0].0, "team-1");
    assert!(matches!(
        lookups[0].1,
        Some(ParentOtelSpan::Json(JsonData::String(ref text))) if text == "span-1"
    ));
    assert!(
        logs.contents()
            .contains("Error getting team object in `/key/generate`")
    );

    let fake = Fake::default()
        .failing_lookup()
        .with_generation(generated("sk-admin"));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "generate"]);
    let calls = fake.calls();
    assert!(calls[0].team.is_none());
}

#[tokio::test]
async fn admin_missing_team_continues_nonadmin400() {
    let fake = Fake::default()
        .failing_lookup()
        .with_generation(generated("sk-admin"));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "generate"]);

    let fake = Fake::default()
        .failing_lookup()
        .with_generation(generated("sk-service"));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let response = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "generate"]);
    assert!(response.response.key.is_some());

    let fake = Fake::default().failing_lookup();
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let error = normal(
        &fake,
        &mut data,
        &caller(Some(UserRole::InternalUser), Some("member-1")),
        &principal(false),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.message,
        "Team not found for team_id=team-1. Non-admin users cannot create keys for non-existent teams."
    );
}

#[tokio::test]
async fn normal_policy_then_team_then_project_limits() {
    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-ordered"));
    let mut data = request(r#"{"team_id":"team-1","project_id":"proj-1"}"#);
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(
        fake.steps(),
        vec![
            "team_lookup:team-1",
            "team_limits",
            "project_limits:proj-1",
            "generate"
        ]
    );
    assert!(fake.calls()[0].team.is_some());

    let fake = Fake::default().with_team(team(r#"{"team_id":"team-1"}"#));
    let mut data = request(r#"{"team_id":"team-1","project_id":"proj-1"}"#);
    let error = normal(
        &fake,
        &mut data,
        &caller(Some(UserRole::InternalUser), Some("member-1")),
        &principal(false),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.message,
        "user member-1 is not a member of team team-1"
    );
    assert_eq!(fake.steps(), vec!["team_lookup:team-1"]);
}

#[tokio::test]
async fn service_team_validation_before_stamp() {
    let fake = Fake::default();
    let mut data = request(r#"{"key_alias":"svc"}"#);
    let failure = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap_err();
    let (status, detail) = http(&failure);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        &DetailValue::Text("a service account key needs a team_id in the request body".to_owned())
    );
    assert!(data.base.base.metadata.is_none());
    assert!(fake.steps().is_empty());

    let fake = Fake::default();
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let failure = service(&fake, None, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap_err();
    let (status, _detail) = http(&failure);
    assert_eq!(status, 400);
    assert!(data.base.base.metadata.is_none());
    assert!(fake.steps().is_empty());
}

async fn service_metadata(text: &str) -> JsonData {
    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-service"));
    let teams = Teams { exists: true };
    let mut data = request(text);
    service(
        &fake,
        Some(&teams),
        &mut data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();
    data.base
        .base
        .metadata
        .clone()
        .expect("the route stamps metadata")
        .expect("the stamp is non-null")
}

#[tokio::test]
async fn service_id_alias_uuid_null_and_existing_falsey() {
    let metadata = service_metadata(r#"{"team_id":"team-1","key_alias":"svc"}"#).await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::String("svc".to_owned()))
    );

    let metadata = service_metadata(r#"{"team_id":"team-1"}"#).await;
    let Some(JsonData::String(random)) = metadata.0.get("service_account_id") else {
        panic!("the stamp is a uuid string");
    };
    assert_eq!(random.len(), 36);
    assert_ne!(random.as_str(), "svc");

    let metadata = service_metadata(
        r#"{"team_id":"team-1","key_alias":"svc","metadata":{"service_account_id":null}}"#,
    )
    .await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::String("svc".to_owned()))
    );

    let metadata = service_metadata(
        r#"{"team_id":"team-1","key_alias":"svc","metadata":{"service_account_id":""}}"#,
    )
    .await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::String(String::new()))
    );

    let metadata = service_metadata(
        r#"{"team_id":"team-1","key_alias":"svc","metadata":{"service_account_id":0}}"#,
    )
    .await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::Number(serde_json::Number::from(0)))
    );

    let metadata = service_metadata(
        r#"{"team_id":"team-1","metadata":{"service_account_id":"existing","other":1}}"#,
    )
    .await;
    assert_eq!(
        metadata.0.get("service_account_id"),
        Some(&JsonData::String("existing".to_owned()))
    );
    assert_eq!(
        metadata.0.get("other"),
        Some(&JsonData::Number(serde_json::Number::from(1)))
    );
}

#[tokio::test]
async fn service_hook_sees_stamp_and_original_owner() {
    let workspace = hook_workspace().await;
    let hook = load(&workspace, "sees_service").await;
    let fake = Fake::default();
    let mut data = request(r#"{"team_id":"team-1","key_alias":"svc","user_id":"owner"}"#);
    let failure = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        Some(&hook),
    )
    .await
    .unwrap_err();
    let (status, detail) = http(&failure);
    assert_eq!(status, 403);
    assert_eq!(detail, &DetailValue::Text("svc|owner".to_owned()));
    assert!(fake.steps().is_empty());
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn service_team_error_tolerated_then_limits_before_policy() {
    let fake = Fake::default()
        .failing_lookup()
        .with_generation(generated("sk-service"));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "generate"]);

    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .failing_team_limits(CaughtFailure::text(429, "team limit".to_owned()));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let failure = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &member("member-1"),
        &principal(false),
        None,
    )
    .await
    .unwrap_err();
    let (status, detail) = http(&failure);
    assert_eq!(status, 429);
    assert_eq!(detail, &DetailValue::Text("team limit".to_owned()));
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "team_limits"]);
}

#[tokio::test]
async fn service_owner_cleared_only_after_policy() {
    let roster =
        r#"{"team_id":"team-1","members_with_roles":[{"user_id":"svc-user","role":"admin"}]}"#;
    let fake = Fake::default().with_team(team(roster));
    let mut data = request(r#"{"team_id":"team-1","user_id":"other"}"#);
    let failure = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &member("svc-user"),
        &principal(false),
        None,
    )
    .await
    .unwrap_err();
    let (status, detail) = http(&failure);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        &DetailValue::Text("user other is not a member of team team-1".to_owned())
    );
    assert_eq!(data.base.base.user_id, Some(Some("other".to_owned())));
    assert_eq!(fake.steps(), vec!["team_lookup:team-1"]);

    let fake = Fake::default()
        .with_team(team(roster))
        .with_generation(generated("sk-service"));
    let mut data = request(r#"{"team_id":"team-1","user_id":"svc-user"}"#);
    service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &member("svc-user"),
        &principal(false),
        None,
    )
    .await
    .unwrap();
    assert_eq!(fake.calls()[0].user_id, Some(None));
    assert_eq!(
        fake.steps(),
        vec!["team_lookup:team-1", "team_limits", "generate"]
    );
}

#[tokio::test]
async fn service_no_added_project_or_budget_route_check() {
    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-service"));
    let mut data =
        request(r#"{"team_id":"team-1","project_id":"proj-1","max_budget":-5,"soft_budget":-5}"#);
    service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        fake.steps(),
        vec!["team_lookup:team-1", "team_limits", "generate"]
    );
    assert_eq!(
        data.base.base.max_budget,
        Some(Some(KeyAmount(Decimal::from(-5_i64))))
    );

    let fake = Fake::default();
    let mut data = request(r#"{"project_id":"proj-1","max_budget":-5}"#);
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .starts_with("max_budget must be a non-negative finite number.")
    );
}

#[tokio::test]
async fn changed_by_forwarded_to_common_generation() {
    let fake = Fake::default().with_generation(generated("sk-normal"));
    let mut data = request("{}");
    normal_with(
        &fake,
        &mut data,
        &admin(),
        &principal(true),
        None,
        Some("actor-1"),
    )
    .await
    .unwrap();
    assert_eq!(fake.calls()[0].changed_by.as_deref(), Some("actor-1"));

    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-service"));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    service_with(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        None,
        Some("actor-2"),
    )
    .await
    .unwrap();
    assert_eq!(fake.calls()[0].changed_by.as_deref(), Some("actor-2"));

    let fake = Fake::default().with_generation(generated("sk-none"));
    let mut data = request("{}");
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(fake.calls()[0].changed_by, None);
}

#[tokio::test]
async fn normal_catch_error_fields_service_no_local_wrapper() {
    let failure = CaughtFailure::Failure {
        class: "RuntimeError",
        message: "boom".to_owned(),
        status: None,
        param: Some("key_alias".to_owned()),
    };
    let fake = Fake::default().failing_generation(failure.clone());
    let mut data = request("{}");
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap_err();
    assert_eq!(error.message, "boom");
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(fake.mapped(), vec![failure.clone()]);

    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .failing_generation(failure.clone());
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let caught = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap_err();
    assert_eq!(caught, failure);
    assert!(fake.mapped().is_empty());

    let http_failure = CaughtFailure::text(409, "stored row conflict".to_owned());
    let fake = Fake::default().failing_generation(http_failure.clone());
    let mut data = request("{}");
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap_err();
    assert_eq!(error.message, "stored row conflict");
    assert_eq!(fake.mapped(), vec![http_failure]);
}

#[tokio::test]
async fn generation_order_partial_writes() {
    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .failing_generation(CaughtFailure::failure(
            "ValueError",
            "the key row was written, then the budget failed".to_owned(),
        ));
    let mut data = request(r#"{"team_id":"team-1","project_id":"proj-1"}"#);
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "the key row was written, then the budget failed"
    );
    assert_eq!(
        fake.steps(),
        vec![
            "team_lookup:team-1",
            "team_limits",
            "project_limits:proj-1",
            "generate"
        ]
    );
    assert_eq!(fake.calls().len(), 1);
    assert_eq!(fake.mapped().len(), 1);
}

#[tokio::test]
async fn generated_raw_key_authenticates_stored_hash_only() {
    let fake = Fake::default().with_generation(generated("sk-raw-secret"));
    let mut data = request("{}");
    let response = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(
        response
            .response
            .key
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .expose_secret(),
        "sk-raw-secret"
    );

    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-service-secret"));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let response = service(
        &fake,
        Some(&Teams { exists: true }),
        &mut data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        response
            .response
            .key
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .expose_secret(),
        "sk-service-secret"
    );
}

#[tokio::test]
async fn source_management_effects_once() {
    let fake = Fake::default().with_generation(generated("sk-once"));
    let mut data = request("{}");
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(fake.calls().len(), 1);
    assert!(fake.mapped().is_empty());

    let fake = Fake::default().failing_generation(CaughtFailure::failure(
        "RuntimeError",
        "generation failed".to_owned(),
    ));
    let mut data = request("{}");
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap_err();
    assert_eq!(fake.calls().len(), 1);
    assert_eq!(fake.mapped().len(), 1);
}
