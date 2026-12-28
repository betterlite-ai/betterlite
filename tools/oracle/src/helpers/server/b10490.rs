use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::auth_context_sources::claude::RoutingNames;
use betterlite_auth::auth_context_sources::claude_view::{
    claude_code_view_ids, is_claude_code_client,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_management::model_listing::caller_aliases::{
    alias_listing_entries, alias_target, caller_alias_maps,
};
use betterlite_server_management::model_listing::display_names::configured_display_names;
use betterlite_server_management::model_listing::team_names::{
    listing_entries, resolve_public_name,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    operation: String,
    #[serde(default)]
    model_list: Vec<Row>,
    #[serde(default)]
    model_names: Vec<String>,
    #[serde(default)]
    available_models: Vec<String>,
    #[serde(default)]
    model_id: String,
    #[serde(default = "default_enabled")]
    use_team_public_model_name: bool,
    #[serde(default = "default_null")]
    key_aliases: Json,
    #[serde(default = "default_null")]
    team_aliases: Json,
    #[serde(default)]
    model_alias_map: BTreeMap<String, String>,
    #[serde(default)]
    key_team_id: Option<String>,
    #[serde(default)]
    listed_team_id: Option<String>,
    #[serde(default)]
    entries: Vec<(String, String)>,
    #[serde(default)]
    listed: BTreeSet<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    routing_names: BTreeSet<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    model_name: String,
    #[serde(default)]
    litellm_params: Option<JsonObject>,
    #[serde(default)]
    model_info: Option<JsonObject>,
    #[serde(default)]
    max_input_tokens: Option<f64>,
}

struct RouteSet<'names>(&'names BTreeSet<String>);

impl RoutingNames for RouteSet<'_> {
    fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }
}

const fn default_null() -> Json {
    Json::Null
}

const fn default_enabled() -> bool {
    true
}

fn deployments(rows: &[Row]) -> Result<Vec<DeploymentSpec>, Box<HelperError>> {
    rows.iter()
        .map(|row| {
            DeploymentSpec::new(
                row.model_name.clone(),
                row.litellm_params.clone().unwrap_or_default(),
                row.model_info.clone().unwrap_or_default(),
                JsonObject::new(),
                || "oracle-id".to_owned(),
            )
        })
        .collect::<Result<Vec<_>, _>>()
        .or_value_error()
}

fn display_info(rows: &[Row]) -> BTreeMap<String, JsonObject> {
    let mut info = BTreeMap::new();
    for row in rows {
        info.entry(row.model_name.clone())
            .or_insert_with(|| row.model_info.clone().unwrap_or_default());
    }
    info
}

fn team_public_names_answer(input: &Input) -> HelperResult {
    let rows = deployments(&input.model_list)?;
    let entries = listing_entries(&input.model_names, &rows, input.use_team_public_model_name);
    Ok(json!({ "entries": entries }))
}

fn resolve_public_name_answer(input: &Input) -> HelperResult {
    let rows = deployments(&input.model_list)?;
    let resolved = resolve_public_name(
        &input.model_id,
        &input.available_models,
        &rows,
        input.use_team_public_model_name,
    );
    Ok(json!({ "model_id": resolved }))
}

fn caller_aliases_answer(input: &Input) -> Value {
    let aliases = caller_alias_maps(
        &input.key_aliases,
        &input.team_aliases,
        input.key_team_id.as_deref(),
        input.listed_team_id.as_deref(),
        &input.model_alias_map,
    );
    let targets = input
        .model_names
        .iter()
        .map(|name| (name.clone(), alias_target(name, &aliases, &input.listed)))
        .collect::<BTreeMap<_, _>>();
    let entries = alias_listing_entries(&input.entries, &aliases);
    json!({ "targets": targets, "entries": entries })
}

fn display_names_answer(input: &Input) -> Value {
    let info = display_info(&input.model_list);
    let names = configured_display_names(&input.entries, &info);
    json!({ "display_names": names })
}

fn claude_code_view_ids_answer(input: &Input) -> Value {
    let rows = input
        .model_list
        .iter()
        .map(|row| (row.model_name.clone(), row.max_input_tokens))
        .collect::<Vec<_>>();
    let selected = is_claude_code_client(&input.headers);
    let view_ids = claude_code_view_ids(&rows, &input.headers, &RouteSet(&input.routing_names));
    json!({
        "is_claude_code_client": selected,
        "view_ids": view_ids,
    })
}

fn answer(input: &Input) -> HelperResult {
    match input.operation.as_str() {
        "team_public_names" => team_public_names_answer(input),
        "resolve_public_name" => resolve_public_name_answer(input),
        "caller_aliases" => Ok(caller_aliases_answer(input)),
        "display_names" => Ok(display_names_answer(input)),
        "claude_code_view_ids" => Ok(claude_code_view_ids_answer(input)),
        other => Err::<Value, String>(format!("unknown operation: {other}")).or_value_error(),
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        answer(input)
    }
}
