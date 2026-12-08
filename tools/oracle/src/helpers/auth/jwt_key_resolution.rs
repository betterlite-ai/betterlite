use std::sync::Arc;

use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_auth::jwt_key_resolution::lookup::managed_agent_denial;
use betterlite_auth::jwt_key_resolution::ports::{AutoRegisterDependencies, LookupDependencies};
use betterlite_auth::jwt_key_resolution::register::resolve_or_register;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_paths::paths::Document;
use serde_json::{Value, json};
use tokio::runtime::Builder;

mod case;
mod script;

use self::case::Scenario;
use self::script::Script;

pub(crate) struct Op;
// _resolve_jwt_to_virtual_key, then the caller's _auto_register_jwt_mapping once the policy validation is scripted.
impl Helper for Op {
    type Input = Scenario;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        runtime.block_on(answer(input))
    }
}
async fn answer(scenario: &Scenario) -> HelperResult {
    let script = Arc::new(Script::new(scenario)?);
    let settings = case::settings(&scenario.fields);
    let claims = Document {
        json: scenario.claims.clone().unwrap_or(Value::Null),
    };
    let outcome = if scenario.managed_agent.unwrap_or(false) {
        Err(managed_agent_denial())
    } else {
        resolved(scenario, &script, &settings, &claims).await
    };
    report(outcome, &script).await
}
async fn resolved(
    scenario: &Scenario,
    script: &Arc<Script>,
    settings: &Settings,
    claims: &Document,
) -> Result<Option<Box<UserAPIKeyAuth>>, Box<AuthFailure>> {
    let source: Option<&dyn JwtMappingSource> = if scenario.database.unwrap_or(true) {
        Some(script.as_ref())
    } else {
        None
    };
    let lookup = LookupDependencies {
        settings,
        source,
        cache: script.as_ref(),
        identity: script.as_ref(),
    };
    let register = AutoRegisterDependencies {
        settings,
        source,
        cache: script.as_ref(),
        identity: script.as_ref(),
        keys: script.as_ref(),
        mappings: script.as_ref(),
    };
    resolve_or_register(claims, &lookup, &register, &scenario.validated).await
}
async fn report(
    outcome: Result<Option<Box<UserAPIKeyAuth>>, Box<AuthFailure>>,
    script: &Script,
) -> HelperResult {
    let events = json!(script.events.lock().await.clone());
    match outcome {
        Ok(key) => Ok(json!({"events": events, "key": key.as_deref().map(key_fields)})),
        Err(failure) => Ok(json!({"error": error_fields(&failure), "events": events})),
    }
}
fn key_fields(key: &UserAPIKeyAuth) -> Value {
    let rendered = serde_json::to_value(key).unwrap_or(Value::Null);
    json!({
        "token": rendered.get("token"),
        "user_id": rendered.get("user_id"),
        "team_id": rendered.get("team_id"),
        "org_id": rendered.get("org_id"),
        "end_user_id": rendered.get("end_user_id"),
        "api_key": rendered.get("api_key"),
    })
}
// B757's public shape for an auth failure: type, param and the status as the code string
fn error_fields(failure: &AuthFailure) -> Value {
    let exception = as_proxy_exception(failure).exception().clone();
    json!({
        "status": exception.code.parse::<u16>().unwrap_or_default(),
        "message": exception.message,
        "type": exception.error_type,
        "param": exception.param.unwrap_or_else(|| "None".to_owned()),
        "code": exception.code,
    })
}
