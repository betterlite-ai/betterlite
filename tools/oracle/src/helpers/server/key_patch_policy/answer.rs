use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_management::error::{CaughtFailure, DetailValue};
use betterlite_server_management::key_patch_policy::deps::PatchDeps;
use betterlite_server_management::key_patch_policy::object_permission::with_validated_object_permission;
use betterlite_server_management::key_patch_policy::validation::validate_update_key_data;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use serde_json::{Value, json};

use super::fakes::Script;
use super::types::{Entry, Input};

struct World {
    caller: CreateCaller,
    auth: UserAPIKeyAuth,
    principal: Principal,
    settings: GeneralSettingsMap,
    reset: BudgetResetSettings,
    timezones: TimeZoneDatabase,
    writer: PostgresStore,
    reader: PostgresStore,
    availability: Availability,
}

impl World {
    fn new(input: &Input) -> Result<Self, Box<HelperError>> {
        let auth = build_auth(input)?;
        let principal = principal_from_key(
            &auth,
            Projection {
                auth_method: AuthMethod::ApiKey,
                issuer: None,
                subject_fallback: None,
                scopes: &[],
                credential_ref: None,
                network: None,
            },
        );
        let settings_source = if input.settings.is_null() {
            json!({})
        } else {
            input.settings.clone()
        };
        let settings = GeneralSettingsMap::from_value(&settings_source).or_value_error()?;
        Ok(Self {
            caller: CreateCaller {
                user_id: input.caller.user_id.clone(),
                user_role: input.caller.user_role,
                team_id: input.caller.team_id.clone(),
                ..CreateCaller::default()
            },
            auth,
            principal,
            settings,
            reset: BudgetResetSettings::default(),
            timezones: TimeZoneDatabase::from_env(),
            writer: PostgresStore { pool: None },
            reader: PostgresStore { pool: None },
            availability: Availability {
                reader_unavailable: AtomicBool::new(false),
                writer_unavailable: AtomicBool::new(false),
            },
        })
    }

    fn deps<'setup>(&'setup self, input: &Input, script: &'setup Script) -> PatchDeps<'setup> {
        let client = input.database.unwrap_or(true).then(|| PrismaClient {
            writer: &self.writer,
            reader: &self.reader,
            availability: &self.availability,
        });
        let now: DateTime<Utc> = DateTime::UNIX_EPOCH;
        PatchDeps {
            caller: &self.caller,
            auth: &self.auth,
            principal: &self.principal,
            client,
            checks: script,
            grants: script,
            settings: &self.settings,
            reset: &self.reset,
            clocks: ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            timezones: &self.timezones,
            llm_router_present: input.router.unwrap_or(true),
        }
    }
}

fn build_auth(input: &Input) -> Result<UserAPIKeyAuth, Box<HelperError>> {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(role) = input.caller.user_role {
        fields.insert(
            String::from("user_role"),
            JsonData::String(role.to_string()),
        );
    }
    if let Some(user_id) = &input.caller.user_id {
        fields.insert(String::from("user_id"), JsonData::String(user_id.clone()));
    }
    if let Some(team_id) = &input.caller.team_id {
        fields.insert(String::from("team_id"), JsonData::String(team_id.clone()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).or_value_error()
}

fn request_data(input: &Input) -> Result<UpdateKeyRequest, Box<HelperError>> {
    UpdateKeyRequest::read(&TypedValue {
        json: input.request.clone(),
    })
    .or_value_error()
}

fn existing_row(input: &Input) -> Result<LiteLLMVerificationToken, Box<HelperError>> {
    serde_json::from_value(input.existing.clone()).or_value_error()
}

fn permission_value(request: &UpdateKeyRequest) -> Result<Value, Box<HelperError>> {
    match &request.base.base.object_permission {
        Some(Some(permission)) => Ok(serde_json::to_value(permission)?),
        Some(None) | None => Ok(Value::Null),
    }
}

fn detail_value(detail: &DetailValue) -> Value {
    match detail {
        DetailValue::Text(text) => Value::String(text.clone()),
        DetailValue::Error(message) => json!({"error": message}),
    }
}

fn view(result: &Result<(), CaughtFailure>, events: Vec<String>, permission: Value) -> Value {
    match result {
        Ok(()) => json!({
            "outcome": "allowed",
            "status": null,
            "detail": null,
            "events": events,
            "writes": [],
            "permission": permission,
        }),
        Err(CaughtFailure::Http { status, detail }) => json!({
            "outcome": "rejected",
            "status": status,
            "detail": detail_value(detail),
            "events": events,
            "writes": [],
            "permission": permission,
        }),
        Err(CaughtFailure::Proxy(_) | CaughtFailure::Failure { .. }) => json!({
            "outcome": "failed",
            "status": null,
            "detail": null,
            "events": events,
            "writes": [],
            "permission": permission,
        }),
    }
}

pub(super) async fn answer(input: &Input) -> HelperResult {
    let world = World::new(input)?;
    let script = Script::new(input)?;
    let mut request = request_data(input)?;
    let existing = existing_row(input)?;
    let deps = world.deps(input, &script);
    let result = match input.entry {
        Entry::Validate => validate_update_key_data(&mut request, &existing, &deps).await,
        Entry::WithPermission => {
            let updated = with_validated_object_permission(&request, None, &existing, &deps).await;
            match updated {
                Ok(updated) => {
                    request = updated;
                    Ok(())
                }
                Err(failure) => Err(failure),
            }
        }
    };
    let permission = permission_value(&request)?;
    Ok(view(&result, script.events(), permission))
}
