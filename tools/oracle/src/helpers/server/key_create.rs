mod harness;
mod outcome;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_access::Settings as KeyAccessSettings;
use betterlite_config::sections::key_create::DefaultKeyGenerateParams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_ops::key_create::service::{CreateRun, create_key};
use betterlite_server_ops::key_create::settings::CreateSettings;
use chrono::Utc;
use harness::{Fixture, MINIMUM_CUSTOM_KEY_LENGTH, NoEvents};
use jiff::tz::TimeZoneDatabase;
use outcome::{StepOut, step_out};
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Builder;

// the identity check_guardrail_opt_out reads for a caller with no exemption; the fixture grants none
const PRINCIPAL: &str = r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Call {
    body: JsonData,
    caller: CreateCaller,
    #[serde(default)]
    team: Option<LiteLLMTeamTableCachedObj>,
    #[serde(default)]
    defaults: Option<DefaultKeyGenerateParams>,
    #[serde(default)]
    organization: Option<OrganizationTable>,
    #[serde(default)]
    memberships: Vec<String>,
    #[serde(default)]
    fail: Option<String>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        let mut steps = Vec::with_capacity(input.calls.len());
        for call in &input.calls {
            steps.push(runtime.block_on(answer(call))?);
        }
        Ok(json!(steps))
    }
}

async fn answer(call: &Call) -> Result<StepOut, Box<HelperError>> {
    let fixture = Fixture::new(call);
    let events = NoEvents;
    let budget_reset = BudgetResetSettings::default();
    let database = TimeZoneDatabase::from_env();
    let key_access = KeyAccessSettings::default();
    let principal: Principal = serde_json::from_str(PRINCIPAL).or_value_error()?;
    let settings = CreateSettings {
        defaults: call.defaults.as_ref(),
        upperbounds: None,
        budget_reset: &budget_reset,
        database_tz: &database,
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        key_access: &key_access,
        minimum_custom_key_length: MINIMUM_CUSTOM_KEY_LENGTH,
        admin_name: Some(LITELLM_PROXY_ADMIN_NAME),
        alias_rule: None,
    };
    let run = CreateRun {
        settings,
        caller: &call.caller,
        principal: &principal,
        team: call.team.as_ref(),
        changed_by: None,
        now: Utc::now(),
        effects: &fixture,
        events: &events,
    };
    let request = GenerateKeyRequest::read(&TypedValue {
        json: call.body.clone(),
    })
    .or_value_error()?;
    let result = create_key(&run, request).await;
    step_out(result, &fixture)
}
