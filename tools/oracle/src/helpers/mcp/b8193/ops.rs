use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::pass_through_registry::PassThroughRegistry;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::sampling_convert::model_preferences::ModelInfo;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_mcp::mcp::sampling_handler::entry::handle_create_message;
use betterlite_server_mcp::mcp::sampling_handler::params::CreateMessageRequestParams;
use betterlite_server_mcp::mcp::sampling_handler::wiring::{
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
    let params = params_of(input)?;
    let caller = caller_of(input)?;
    let fixture = Fixture::of(input)?;
    fixture.call(&params, caller.as_ref()).await
}

// the rows, budget denial, pipeline and header state one case seeds
struct Fixture {
    entities: Entities,
    admission: Admission,
    budget: ScriptedBudget,
    pipeline: Unscripted,
    registry: PassThroughRegistry,
    raw_headers: Vec<(String, String)>,
    client_ip: Option<String>,
    aliases: BTreeMap<String, String>,
    router_names: Vec<String>,
    model_list: Vec<String>,
    model_info: BTreeMap<String, ModelInfo>,
    default_model: Option<String>,
}

impl Fixture {
    fn of(input: &Input) -> Result<Self, Box<HelperError>> {
        let entities = entities_of(input)?;
        let admission = Admission {
            memberships: MembershipRows {
                row: row_of(input.membership.as_ref())?,
            },
        };
        let budget = ScriptedBudget {
            denial: input.budget_denial.clone(),
        };
        Ok(Self {
            entities,
            admission,
            budget,
            pipeline: Unscripted,
            registry: PassThroughRegistry {
                root_path: String::new(),
                registrations: Vec::new(),
            },
            raw_headers: header_lines(input),
            client_ip: input.client_ip.clone(),
            aliases: BTreeMap::new(),
            router_names: Vec::new(),
            model_list: Vec::new(),
            model_info: BTreeMap::new(),
            default_model: input.default_model.clone(),
        })
    }

    async fn call(
        &self,
        params: &CreateMessageRequestParams,
        caller: Option<&UserAPIKeyAuth>,
    ) -> Result<Value, Box<HelperError>> {
        let headers = (!self.raw_headers.is_empty()).then_some(self.raw_headers.as_slice());
        let context = SamplingContext {
            raw_headers: headers,
            client_ip: self.client_ip.as_deref(),
        };
        let models = ModelAccessContext {
            view: None,
            global_model_aliases: &self.aliases,
            compaction: None,
            provider: &UNRESOLVED,
            max_recurse_depth: 5,
        };
        let team_admission = self.admission.team_admission(&models);
        let wiring = SamplingWiring {
            catalog: SamplingCatalog {
                router_model_names: &self.router_names,
                model_list_names: &self.model_list,
                model_info: &self.model_info,
                default_model: self.default_model.as_deref(),
                fallback_sampling_model: None,
            },
            access: SamplingAccess {
                context: &models,
                teams: None,
                entities: Some(&self.entities),
                admission: Some(&team_admission),
            },
            budget: &self.budget,
            pipeline: &self.pipeline,
            route_registry: &self.registry,
            route_exclusions: &[],
        };
        match handle_create_message(&wiring, &context, params, caller).await {
            Ok(response) => {
                serde_json::to_value(&response).map_err(|error| failure(error.to_string()))
            }
            Err(exception) => Err(failure(exception.message.clone())),
        }
    }
}

fn params_of(input: &Input) -> Result<CreateMessageRequestParams, Box<HelperError>> {
    let params =
        serde_json::from_value(input.params.clone()).map_err(|error| failure(error.to_string()))?;
    Ok(params)
}

fn caller_of(input: &Input) -> Result<Option<UserAPIKeyAuth>, Box<HelperError>> {
    match input.token.as_ref() {
        Some(fields) => {
            let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields.clone()))
                .map_err(|error| failure(error.to_string()))?;
            Ok(Some(caller))
        }
        None => Ok(None),
    }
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

fn row_of<T>(raw: Option<&Value>) -> Result<Option<T>, Box<HelperError>>
where
    T: DeserializeOwned,
{
    let Some(value) = raw else {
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
