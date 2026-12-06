mod answer;
mod input;
mod world;

use betterlite_logging::callback_config::FeatureFlags;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::member_request_contracts::callbacks::AddTeamCallback;
use betterlite_server_management::team_callbacks::TeamCallbackDeps;
use betterlite_server_management::team_callbacks::add::add_team_callback;
use betterlite_server_management::team_callbacks::delete::delete_team_callback;
use betterlite_server_management::team_callbacks::error::CallbackFailure;
use betterlite_server_management::team_callbacks::store::TeamCallbackStore;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use self::answer::{Outcome, project};
use self::input::{Call, Input, Operation};

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| failure(error.to_string()))?;
        runtime.block_on(async {
            let mut answers: Vec<Value> = Vec::with_capacity(input.calls.len());
            for call in &input.calls {
                answers.push(answer(call).await?);
            }
            Ok(json!(answers))
        })
    }
}

// one call: the world it runs in, the callback it registers or removes, and the member it acts as
struct SetUp {
    world: world::World,
    callback: AddTeamCallback,
    team_caller: TeamCaller,
    identity: CallerIdentity,
}

// the case's world, the decoded callback body and the caller the route builds, in that order
fn set_up(call: &Call) -> Result<SetUp, Box<HelperError>> {
    let world = world::build(call).map_err(failure)?;
    let callback = callback_of(call)?;
    let team_caller = TeamCaller {
        user_id: Some(call.caller.user_id.clone()),
        user_role: call.caller.user_role,
        team_id: None,
        team_service_account: false,
    };
    let identity = CallerIdentity {
        user_id: Some(call.caller.user_id.clone()),
        api_key: None,
        metadata: None,
        team_metadata: None,
    };
    Ok(SetUp {
        world,
        callback,
        team_caller,
        identity,
    })
}

// the one domain call, with the deps the route builds around the state
async fn run_operation(call: &Call, setup: &SetUp) -> Result<Outcome, CallbackFailure> {
    let store: Option<&dyn TeamCallbackStore> = call.database.then_some(&setup.world.store);
    let deps = TeamCallbackDeps {
        store,
        access: &setup.world.access,
        cipher: &setup.world.cipher,
        cache: &setup.world.cache,
        audit: &setup.world.audit,
        flags: FeatureFlags {
            otel_v2_enabled: false,
        },
        caller: &setup.team_caller,
        identity: &setup.identity,
        litellm_changed_by: call.litellm_changed_by.as_deref(),
    };
    match call.operation {
        Operation::Add => add_team_callback(&deps, &call.team_id, &setup.callback)
            .await
            .map(|row| Outcome::Added(Box::new(row))),
        Operation::Delete => {
            delete_team_callback(&deps, &call.team_id, &call.callback.callback_name)
                .await
                .map(|deleted| Outcome::Deleted(Box::new(deleted)))
        }
    }
}

// one call: a fresh world from the case, the one operation, then what it left behind
async fn answer(call: &Call) -> HelperResult {
    let setup = set_up(call)?;
    let outcome = run_operation(call, &setup).await;
    Ok(project(
        &call.team_id,
        outcome,
        world::metadata(&setup.world),
    ))
}

// the route's AddTeamCallback decode, minus the HTTP 422 it turns a rejection into
fn callback_of(call: &Call) -> Result<AddTeamCallback, Box<HelperError>> {
    let callback_type = serde_json::to_value(call.callback.callback_type)
        .map_err(|error| failure(error.to_string()))?;
    let value = json!({
        "callback_name": call.callback.callback_name,
        "callback_type": callback_type,
        "callback_vars": call.callback.callback_vars,
    });
    let body: Json = serde_json::from_value(value).map_err(|error| failure(error.to_string()))?;
    AddTeamCallback::from_value(&body).map_err(|error| failure(error.to_string()))
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "Internal".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
