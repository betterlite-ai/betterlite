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

mod normal;
mod service;
