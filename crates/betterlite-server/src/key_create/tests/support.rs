use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_access::Settings as KeyAccessSettings;
use betterlite_config::sections::key_create::DefaultKeyGenerateParams;
use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_logging::callback_config::FeatureFlags;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::key_create::caller::CreateCaller;
use crate::key_create::effects::{CreateEvents, GeneratedDelivery, KeyCreateEffects, SoftBudget};
use crate::key_create::error::KeyCreateError;
use crate::key_create::service::{CreateRun, CreatedKey, create_key};
use crate::key_create::settings::CreateSettings;
use crate::key_events::types::{GeneratedEvent, KeyEventCaller};
use crate::key_fields::decode::TypedValue;
use crate::key_fields::request::GenerateKeyRequest;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_persistence::Row;
use crate::key_persistence::input::GenerateKeyInput;

pub fn created(result: Result<CreatedKey, KeyCreateError>) -> CreatedKey {
    match result {
        Ok(key) => key,
        Err(error) => panic!("expected a created key, got {error:?}"),
    }
}

pub fn failure(result: Result<CreatedKey, KeyCreateError>) -> KeyCreateError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("expected the create to fail"),
    }
}

pub fn request(text: &str) -> GenerateKeyRequest {
    let json: JsonData = serde_json::from_str(text).expect("request JSON");
    GenerateKeyRequest::read(&TypedValue { json }).expect("typed request")
}

pub fn principal() -> Principal {
    serde_json::from_str(r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#)
        .expect("principal")
}

pub fn admin_caller() -> CreateCaller {
    CreateCaller {
        user_id: Some("caller".to_owned()),
        user_role: Some(UserRole::ProxyAdmin),
        team_id: None,
        is_session_token: false,
        max_budget: None,
        user_max_budget: None,
        token: None,
        api_key: None,
        metadata: None,
        team_metadata: None,
        team_service_account: false,
    }
}

pub fn user_caller() -> CreateCaller {
    CreateCaller {
        user_id: Some("caller".to_owned()),
        user_role: None,
        team_id: None,
        is_session_token: false,
        max_budget: None,
        user_max_budget: None,
        token: None,
        api_key: None,
        metadata: None,
        team_metadata: None,
        team_service_account: false,
    }
}

pub fn team(text: &str) -> LiteLLMTeamTableCachedObj {
    serde_json::from_str(text).expect("team row")
}

pub struct RecordedBudget {
    pub soft_budget: Decimal,
    pub model_max_budget: BTreeMap<String, JsonData>,
    pub created_by: Option<String>,
}

#[derive(Default)]
pub struct FakeEffects {
    pub database: bool,
    pub fail_at: Option<&'static str>,
    pub soft_budget_id: Option<String>,
    pub log: Mutex<Vec<&'static str>>,
    pub budgets: Mutex<Vec<RecordedBudget>>,
    pub inputs: Mutex<Vec<GenerateKeyInput>>,
    pub resource_permission: Mutex<Option<JsonData>>,
    pub saved_permission: Mutex<Option<JsonData>>,
    pub alias: Mutex<Option<String>>,
    pub organization: Mutex<Option<OrganizationTable>>,
}

impl FakeEffects {
    pub fn record(&self, step: &'static str) -> Result<(), KeyCreateError> {
        self.log.lock().expect("log").push(step);
        if self.fail_at == Some(step) {
            return Err(KeyCreateError::http(500, format!("{step} failed")));
        }
        Ok(())
    }

    pub fn steps(&self) -> Vec<&'static str> {
        self.log.lock().expect("log").clone()
    }
}

#[async_trait]
impl KeyCreateEffects for FakeEffects {
    fn has_database(&self) -> bool {
        self.database
    }

    async fn end_user_budget(&self, _requested: Option<&str>) -> Result<(), KeyCreateError> {
        self.record("end_user_budget")
    }

    async fn output_token_estimates(
        &self,
        _data: &GenerateKeyRequest,
    ) -> Result<(), KeyCreateError> {
        self.record("output_token_estimates")
    }

    async fn batch_limits(&self, _data: &GenerateKeyRequest) -> Result<(), KeyCreateError> {
        self.record("batch_limits")
    }

    async fn service_account_team(&self) -> Result<(), KeyCreateError> {
        self.record("service_account_team")
    }

    async fn custom_policy(&self, _data: &GenerateKeyRequest) -> Result<(), KeyCreateError> {
        self.record("custom_policy")
    }

    async fn create_soft_budget(
        &self,
        budget: SoftBudget<'_>,
    ) -> Result<Option<String>, KeyCreateError> {
        self.record("create_soft_budget")?;
        self.budgets.lock().expect("budgets").push(RecordedBudget {
            soft_budget: budget.soft_budget,
            model_max_budget: budget.model_max_budget.clone(),
            created_by: budget.created_by.map(str::to_owned),
        });
        Ok(self.soft_budget_id.clone())
    }

    async fn validate_resources(
        &self,
        permission: Option<&mut JsonData>,
        _team: Option<&TeamFields>,
        _is_proxy_admin: bool,
    ) -> Result<(), KeyCreateError> {
        self.record("validate_resources")?;
        *self.resource_permission.lock().expect("permission") = permission.as_deref().cloned();
        Ok(())
    }

    async fn set_object_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), KeyCreateError> {
        self.record("set_object_permission")?;
        *self.saved_permission.lock().expect("saved") = fields.get("object_permission").cloned();
        Ok(())
    }

    async fn unique_alias(&self, alias: Option<&str>) -> Result<(), KeyCreateError> {
        self.record("unique_alias")?;
        *self.alias.lock().expect("alias") = alias.map(str::to_owned);
        Ok(())
    }

    async fn validate_org_assignment(
        &self,
        _caller_user_id: Option<&str>,
        _organization_id: &str,
    ) -> Result<(), KeyCreateError> {
        self.record("validate_org_assignment")
    }

    async fn load_organization(
        &self,
        _organization_id: &str,
    ) -> Result<Option<OrganizationTable>, KeyCreateError> {
        self.record("load_organization")?;
        Ok(self.organization.lock().expect("organization").clone())
    }

    async fn org_limits(
        &self,
        _organization: &OrganizationTable,
        _request: &KeyLimitRequest,
    ) -> Result<(), KeyCreateError> {
        self.record("org_limits")
    }

    async fn persist(&self, input: &GenerateKeyInput) -> Result<Row, KeyCreateError> {
        self.record("persist")?;
        self.inputs.lock().expect("inputs").push(input.clone());
        let mut row = Row::new();
        row.insert("token".to_owned(), JsonData::String("sk-plain".to_owned()));
        row.insert("token_id".to_owned(), JsonData::String("hash-1".to_owned()));
        Ok(row)
    }
}

#[derive(Default)]
pub struct FakeEvents {
    pub scheduled: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeEvents {
    pub fn scheduled(&self) -> Vec<(String, Option<String>)> {
        self.scheduled.lock().expect("scheduled").clone()
    }
}

impl CreateEvents for FakeEvents {
    fn schedule_generated(
        &self,
        event: GeneratedEvent,
        _caller: KeyEventCaller,
        changed_by: Option<&str>,
    ) {
        let alias = event
            .data
            .base
            .base
            .key_alias
            .as_ref()
            .and_then(Option::as_ref)
            .cloned()
            .unwrap_or_default();
        self.scheduled
            .lock()
            .expect("scheduled")
            .push((alias, changed_by.map(str::to_owned)));
    }
}

pub struct Delivery;

#[async_trait]
impl GeneratedDelivery for Delivery {
    async fn deliver(
        self: std::sync::Arc<Self>,
        _event: GeneratedEvent,
        _caller: KeyEventCaller,
        _changed_by: Option<String>,
    ) {
    }
}

pub struct Harness {
    pub effects: FakeEffects,
    pub events: FakeEvents,
    pub caller: CreateCaller,
    pub principal: Principal,
    pub team: Option<LiteLLMTeamTableCachedObj>,
    pub changed_by: Option<String>,
    pub defaults: DefaultKeyGenerateParams,
    pub upperbounds: UpperboundKeyGenerateParams,
    pub budget_reset: BudgetResetSettings,
    pub database: TimeZoneDatabase,
    pub key_access: KeyAccessSettings,
    pub minimum_custom_key_length: i64,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            effects: FakeEffects {
                database: true,
                fail_at: None,
                soft_budget_id: Some("budget-soft".to_owned()),
                log: Mutex::new(Vec::new()),
                budgets: Mutex::new(Vec::new()),
                inputs: Mutex::new(Vec::new()),
                resource_permission: Mutex::new(None),
                saved_permission: Mutex::new(None),
                alias: Mutex::new(None),
                organization: Mutex::new(None),
            },
            events: FakeEvents::default(),
            caller: admin_caller(),
            principal: principal(),
            team: None,
            changed_by: None,
            defaults: DefaultKeyGenerateParams::default(),
            upperbounds: UpperboundKeyGenerateParams::default(),
            budget_reset: BudgetResetSettings::default(),
            database: TimeZoneDatabase::from_env(),
            key_access: KeyAccessSettings::default(),
            minimum_custom_key_length: 8,
        }
    }
}

impl Harness {
    pub fn run(&self) -> CreateRun<'_> {
        CreateRun {
            settings: CreateSettings {
                defaults: Some(&self.defaults),
                upperbounds: Some(&self.upperbounds),
                budget_reset: &self.budget_reset,
                database_tz: &self.database,
                flags: FeatureFlags {
                    otel_v2_enabled: false,
                },
                key_access: &self.key_access,
                minimum_custom_key_length: self.minimum_custom_key_length,
                admin_name: Some("litellm_proxy_admin"),
                alias_rule: None,
            },
            caller: &self.caller,
            principal: &self.principal,
            team: self.team.as_ref(),
            changed_by: self.changed_by.as_deref(),
            now: Utc::now(),
            effects: &self.effects,
            events: &self.events,
        }
    }

    pub async fn create(&self, text: &str) -> Result<CreatedKey, KeyCreateError> {
        create_key(&self.run(), request(text)).await
    }

    pub fn input(&self) -> GenerateKeyInput {
        self.effects
            .inputs
            .lock()
            .expect("inputs")
            .first()
            .cloned()
            .expect("a persisted input")
    }
}
