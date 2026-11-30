use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::sampling_convert::model_preferences::ModelInfo;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server::mcp::sampling_handler::entry::handle_create_message;
use betterlite_server::mcp::sampling_handler::params::CreateMessageRequestParams;
use betterlite_server::mcp::sampling_handler::ports::SamplingEntities;
use betterlite_server::mcp::sampling_handler::wiring::{
    SamplingAccess, SamplingCatalog, SamplingContext, SamplingWiring,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::runtime::Builder;

use super::fakes::{Admission, Entities, MembershipRows, ScriptedBudget, Unscripted};
use super::input::Input;

static UNRESOLVED: UnresolvedProviderInference = UnresolvedProviderInference;

pub(crate) fn run(input: &Input) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| failure(error.to_string()))?;
    runtime.block_on(answer(input))
}

// one createMessage call through the real handler with the case's rows, budget denial and headers
async fn answer(input: &Input) -> Result<Value, Box<HelperError>> {
    let caller = caller_of(input)?;
    let params = params_of(input)?;
    let entities = entities_of(input)?;
    let admission = Admission {
        memberships: MembershipRows {
            row: row_of(input.membership.as_ref())?,
        },
    };
    let budget = ScriptedBudget {
        denial: input.budget_denial.clone(),
    };
    let pipeline = Unscripted;
    let registry = PassThroughRegistry {
        root_path: String::new(),
        registrations: Vec::new(),
    };
    let raw_headers = header_lines(input);
    let headers = if raw_headers.is_empty() {
        None
    } else {
        Some(raw_headers.as_slice())
    };
    let context = SamplingContext {
        raw_headers: headers,
        client_ip: input.client_ip.as_deref(),
    };
    let aliases = BTreeMap::new();
    let models = ModelAccessContext {
        view: None,
        global_model_aliases: &aliases,
        compaction: None,
        provider: &UNRESOLVED,
        max_recurse_depth: 5,
    };
    let team_admission = admission.team_admission(&models);
    let router_names: Vec<String> = Vec::new();
    let model_list: Vec<String> = Vec::new();
    let model_info: BTreeMap<String, ModelInfo> = BTreeMap::new();
    let wiring = SamplingWiring {
        catalog: SamplingCatalog {
            router_model_names: &router_names,
            model_list_names: &model_list,
            model_info: &model_info,
            default_model: input.default_model.as_deref(),
            fallback_sampling_model: None,
        },
        access: SamplingAccess {
            context: &models,
            teams: None,
            entities: Some(&entities as &dyn SamplingEntities),
            admission: Some(&team_admission),
        },
        budget: &budget,
        pipeline: &pipeline,
        route_registry: &registry,
        route_exclusions: &[],
    };
    match handle_create_message(&wiring, &context, &params, caller.as_ref()).await {
        Ok(response) => serde_json::to_value(&response).map_err(|error| failure(error.to_string())),
        Err(exception) => Err(failure(exception.message.clone())),
    }
}

fn params_of(input: &Input) -> Result<CreateMessageRequestParams, Box<HelperError>> {
    let params =
        serde_json::from_value(input.params.clone()).map_err(|error| failure(error.to_string()))?;
    Ok(params)
}

fn caller_of(input: &Input) -> Result<Option<UserAPIKeyAuth>, Box<HelperError>> {
    let Some(fields) = input.token.as_ref() else {
        return Ok(None);
    };
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields.clone()))
        .map_err(|error| failure(error.to_string()))?;
    Ok(Some(caller))
}

fn entities_of(input: &Input) -> Result<Entities, Box<HelperError>> {
    let team = row_of(input.team.as_ref())?;
    let user = row_of(input.user.as_ref())?;
    let project = row_of(input.project.as_ref())?;
    Ok(Entities {
        team,
        user,
        project,
    })
}

fn row_of<T>(value: Option<&Value>) -> Result<Option<T>, Box<HelperError>>
where
    T: DeserializeOwned,
{
    let Some(value) = value else {
        return Ok(None);
    };
    let row = serde_json::from_value(value.clone()).map_err(|error| failure(error.to_string()))?;
    Ok(Some(row))
}

fn header_lines(input: &Input) -> Vec<(String, String)> {
    input
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

fn failure(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: String::from("HelperFailure"),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
