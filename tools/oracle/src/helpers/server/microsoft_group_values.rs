use std::collections::BTreeMap;

use betterlite_auth::sso_types::records::DefaultTeamSsoParams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_management::microsoft_group_sync::decode::{
    decode_microsoft_graph_page, directory_group_ids,
};
use betterlite_server_management::microsoft_group_sync::defaults::{
    TeamDefaults, cast_default_team_params,
};
use betterlite_server_management::microsoft_group_sync::error::GraphSyncError;
use betterlite_server_management::team_request_contracts::create::NewTeamRequest;
use serde::Deserialize;
use serde_json::{Map, Value, json};

// the NewTeamRequest.model_dump() keys both overlays share with the typed defaults
const PROJECTED: [&str; 9] = [
    "team_id",
    "team_alias",
    "organization_id",
    "team_member_permissions",
    "models",
    "tpm_limit",
    "rpm_limit",
    "max_budget",
    "budget_duration",
];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Function {
    GraphProjection,
    DictionaryDefaults,
    TypedDefaults,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    function: Function,
    #[serde(default)]
    page: Option<Value>,
    #[serde(default)]
    default_team_params: Option<BTreeMap<String, JsonData>>,
    #[serde(default)]
    team_id: Option<String>,
    #[serde(default)]
    team_name: Option<String>,
    #[serde(default)]
    params: Option<DefaultTeamSsoParams>,
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("the {function} function needs a {field}")]
    Missing {
        function: &'static str,
        field: &'static str,
    },
    #[error(transparent)]
    Graph(#[from] GraphSyncError),
    #[error("a helper document could not be encoded: {0}")]
    Encode(#[source] serde_json::Error),
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        answer(input).or_value_error()
    }
}

fn answer(input: &Input) -> Result<Value, Failure> {
    match input.function {
        Function::GraphProjection => graph_projection(input),
        Function::DictionaryDefaults => dictionary_defaults(input),
        Function::TypedDefaults => typed_defaults(input),
    }
}

// _cast_graph_api_response_dict and _get_group_ids_from_graph_api_response on one raw page
fn graph_projection(input: &Input) -> Result<Value, Failure> {
    let page = input.page.as_ref().ok_or(Failure::Missing {
        function: "graph_projection",
        field: "page",
    })?;
    let bytes = serde_json::to_vec(page).map_err(Failure::Encode)?;
    let response = decode_microsoft_graph_page(&bytes)?;
    let group_ids = directory_group_ids(&response);
    Ok(json!({ "response": response, "group_ids": group_ids }))
}

// the dict branch of _cast_and_deepcopy_litellm_default_team_params
fn dictionary_defaults(input: &Input) -> Result<Value, Failure> {
    let defaults = input.default_team_params.as_ref().ok_or(Failure::Missing {
        function: "dictionary_defaults",
        field: "default_team_params",
    })?;
    let team_id = input.team_id.as_deref().ok_or(Failure::Missing {
        function: "dictionary_defaults",
        field: "team_id",
    })?;
    overlay(
        team_id,
        input.team_name.as_deref(),
        TeamDefaults::Dictionary(defaults),
    )
}

// the DefaultTeamSSOParams branch of _cast_and_deepcopy_litellm_default_team_params
fn typed_defaults(input: &Input) -> Result<Value, Failure> {
    let params = input.params.as_ref().ok_or(Failure::Missing {
        function: "typed_defaults",
        field: "params",
    })?;
    let team_id = input.team_id.as_deref().ok_or(Failure::Missing {
        function: "typed_defaults",
        field: "team_id",
    })?;
    overlay(
        team_id,
        input.team_name.as_deref(),
        TeamDefaults::Typed(params),
    )
}

fn overlay(
    team_id: &str,
    team_name: Option<&str>,
    defaults: TeamDefaults<'_>,
) -> Result<Value, Failure> {
    let request = cast_default_team_params(team_id, team_name, defaults)?;
    projection(&request)
}

// the validated request's model_dump() restricted to the keys the defaults can move
fn projection(request: &NewTeamRequest) -> Result<Value, Failure> {
    let document = serde_json::to_value(request).map_err(Failure::Encode)?;
    let projected: Map<String, Value> = PROJECTED
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
                document.get(*name).cloned().unwrap_or(Value::Null),
            )
        })
        .collect();
    Ok(Value::Object(projected))
}
