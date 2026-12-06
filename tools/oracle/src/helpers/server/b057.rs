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

// one call: a fresh store, cache and access roster from the case, the one write, then what it left
async fn answer(call: &Call) -> HelperResult {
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
    let outcome = {
        let store: Option<&dyn TeamCallbackStore> = if call.database {
            Some(&world.store)
        } else {
            None
        };
        let deps = TeamCallbackDeps {
            store,
            access: &world.access,
            cipher: &world.cipher,
            cache: &world.cache,
            audit: &world.audit,
            flags: FeatureFlags {
                otel_v2_enabled: false,
            },
            caller: &team_caller,
            identity: &identity,
            litellm_changed_by: call.litellm_changed_by.as_deref(),
        };
        match call.operation {
            Operation::Add => add_team_callback(&deps, &call.team_id, &callback)
                .await
                .map(Outcome::Added),
            Operation::Delete => {
                delete_team_callback(&deps, &call.team_id, &call.callback.callback_name)
                    .await
                    .map(Outcome::Deleted)
            }
        }
    };
    Ok(project(&call.team_id, outcome, world::metadata(&world)))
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
