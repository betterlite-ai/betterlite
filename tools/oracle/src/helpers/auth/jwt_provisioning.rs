mod fixtures;

use std::fmt::Display;

use betterlite_auth::identity_grants::resolver::GrantResolver;
use betterlite_auth::jwt_claims::claims::JwtClaims;
use betterlite_auth::jwt_provisioning::error::ProvisioningError;
use betterlite_auth::jwt_provisioning::objects::{ObjectReads, Objects};
use betterlite_auth::jwt_provisioning::{ProvisioningDeps, ProvisioningRequest, provision};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_paths::paths::Document;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use self::fixtures::case::Scenario;
use self::fixtures::script::{Script, sorted};

pub(crate) struct Op;

impl Helper for Op {
    type Input = Scenario;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(failure)?;
        runtime.block_on(answer(input))
    }
}

// authorize_jwt's provisioning half over scripted reads and writes, answered as the events and objects it produced.
async fn answer(scenario: &Scenario) -> Result<Value, Box<HelperError>> {
    let script = Script::new(scenario)?;
    let identity = GrantResolver {
        users: &script,
        teams: &script,
        memberships: &script,
    };
    let claims_settings = scenario.fields.auth_settings();
    let settings = scenario.fields.settings();
    let claims = JwtClaims {
        claims: Document {
            json: scenario.claims.clone(),
        },
        settings: &claims_settings,
        trusted_issuers: &[],
    };
    let request = ProvisioningRequest {
        team_id: scenario.request.team_id.clone(),
        team: script.team().cloned(),
        user_id_upsert: scenario.request.user_id_upsert,
    };
    let deps = ProvisioningDeps {
        settings: &settings,
        reads: ObjectReads {
            orgs: &script,
            identity: &identity,
            end_users: &script,
        },
        writes: &script,
        cache: &script,
        database_connected: scenario.database,
    };
    Ok(outcome_value(
        provision(&claims, &request, deps).await,
        script.events(),
    ))
}

// The report a case compares: the recorded events beside the objects read or the public error shape.
fn outcome_value(outcome: Result<Objects, ProvisioningError>, events: Vec<String>) -> Value {
    match outcome {
        Ok(objects) => json!({"events": events, "objects": objects_value(&objects)}),
        Err(error) => json!({
            "events": events,
            "error": error_fields(&error.into_proxy_exception()),
        }),
    }
}

fn objects_value(objects: &Objects) -> Value {
    json!({
        "user": objects.user.as_ref().map(user_value),
        "organization_id": objects
            .organization
            .as_ref()
            .and_then(|organization| organization.organization_id.clone()),
        "end_user_id": objects.end_user.as_ref().map(|end_user| end_user.user_id.clone()),
        "membership": objects.membership.as_ref().map(membership_value),
        "effective_user_id": objects.effective_user_id.clone(),
    })
}

fn user_value(user: &LiteLLMUserTable) -> Value {
    json!({
        "user_id": user.user_id.clone(),
        "user_email": user.user_email.clone(),
        "user_role": user.user_role.clone(),
        "teams": sorted(&user.teams),
    })
}

fn membership_value(membership: &LiteLLMTeamMembership) -> Value {
    json!({
        "user_id": membership.user_id.clone(),
        "team_id": membership.team_id.clone(),
    })
}

// The public shape auth_exception_handler gives the exception: numeric status, message, type, param and code.
fn error_fields(exception: &ProxyException) -> Value {
    json!({
        "status": exception.code.parse::<i64>().unwrap_or_default(),
        "message": exception.message.clone(),
        "type": exception.error_type.clone(),
        "param": exception.param.as_deref().unwrap_or("None"),
        "code": exception.code.clone(),
    })
}

fn failure<Error>(error: Error) -> Box<HelperError>
where
    Error: Display,
{
    Box::new(HelperError {
        class: "ValueError".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}
