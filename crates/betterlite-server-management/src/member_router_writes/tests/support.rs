#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::member_router_writes::fixtures::scenario::input::{
    FailureInput, MembershipInput, ModelInput, OrganizationInput, ProjectInput, Scenario,
    TeamInput, WriteInput,
};
use crate::member_router_writes::fixtures::scenario::outcome::{ErrorView, GrantView, Outcome};

const CALLER: &str = r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1"}"#;
const PROJECT_CALLER: &str = r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1","project_id":"project-1"}"#;
const MODEL_INFO: &str = r#"{"team_id":"team-1"}"#;
pub(super) const SIMPLE: &str = r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#;

pub(super) enum Expect {
    Exact(Box<Outcome>),
    Denial(&'static str, &'static str),
    Internal(&'static str),
}

pub(super) fn obj(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(super) fn json_value(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| String::from(*value)).collect()
}

fn params(config: &str, default: Option<&str>) -> JsonObject {
    let mut params = JsonObject::new();
    params.insert(
        "model".to_owned(),
        Json::Text("auto_router/complexity_router".to_owned()),
    );
    params.insert("complexity_router_config".to_owned(), json_value(config));
    params.insert(
        "complexity_router_default_model".to_owned(),
        default.map_or(Json::Null, |model| Json::Text(model.to_owned())),
    );
    params
}

fn deployment(name: &str, params: JsonObject, info: &str) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert("model_name".to_owned(), Json::Text(name.to_owned()));
    body.insert("litellm_params".to_owned(), Json::Object(params));
    body.insert("model_info".to_owned(), json_value(info));
    body
}

pub(super) fn create(name: &str, config: &str, default: Option<&str>) -> WriteInput {
    WriteInput::Create {
        deployment: deployment(name, params(config, default), MODEL_INFO),
    }
}

pub(super) fn stored_with(model: &str, info: &str) -> JsonObject {
    let mut params = params(SIMPLE, Some("gpt-4o-mini"));
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    let mut row = deployment("my-router", params, info);
    row.insert("created_by".to_owned(), Json::Text("user-1".to_owned()));
    row
}

pub(super) fn stored(info: &str) -> JsonObject {
    stored_with("auto_router/complexity_router", info)
}

pub(super) fn stored_public(public_name: &str) -> JsonObject {
    let mut row = stored(r#"{"id":"router-1","team_id":"team-1"}"#);
    let info = JsonObject::from([
        ("id".to_owned(), Json::Text("router-1".to_owned())),
        (
            "team_public_model_name".to_owned(),
            Json::Text(public_name.to_owned()),
        ),
        ("team_id".to_owned(), Json::Text("team-1".to_owned())),
    ]);
    row.insert("model_info".to_owned(), Json::Object(info));
    row
}

pub(super) fn stored_by(info: &str, owner: &str) -> JsonObject {
    let mut row = stored(info);
    row.insert("created_by".to_owned(), Json::Text(owner.to_owned()));
    row
}

pub(super) fn with_updated_at(mut row: JsonObject, stamp: &str) -> JsonObject {
    row.insert("updated_at".to_owned(), Json::Text(stamp.to_owned()));
    row
}

pub(super) fn update(patch: JsonObject, existing: JsonObject) -> WriteInput {
    WriteInput::Update { patch, existing }
}

pub(super) fn model(name: &str) -> ModelInput {
    ModelInput {
        model_name: name.to_owned(),
        model: format!("openai/{name}"),
    }
}

pub(super) fn world(write: WriteInput) -> Scenario {
    let team = TeamInput {
        team_id: "team-1".to_owned(),
        models: names(&["gpt-4o-mini", "router-target"]),
        members: names(&["user-1"]),
        permissions: Some(vec!["/auto_router/manage".to_owned()]),
        blocked: false,
        organization_id: None,
        aliases: BTreeMap::new(),
    };
    Scenario {
        write,
        caller: obj(CALLER),
        team,
        membership: None,
        organization: None,
        project: None,
        catalog: vec![model("gpt-4o-mini"), model("router-target")],
        failure: FailureInput::None,
        objects: true,
    }
}

pub(super) fn with_caller(mut scenario: Scenario, caller: &str) -> Scenario {
    scenario.caller = obj(caller);
    scenario
}

pub(super) fn with_team(mut scenario: Scenario, models: &[&str], members: &[&str]) -> Scenario {
    scenario.team.models = names(models);
    scenario.team.members = names(members);
    scenario
}

pub(super) fn with_catalog(mut scenario: Scenario, entries: &[(&str, &str)]) -> Scenario {
    let mut catalog = Vec::new();
    for (name, model_name) in entries {
        catalog.push(ModelInput {
            model_name: (*name).to_owned(),
            model: (*model_name).to_owned(),
        });
    }
    scenario.catalog = catalog;
    scenario
}

pub(super) fn with_alias(mut scenario: Scenario, alias: &str, target: &str) -> Scenario {
    scenario
        .team
        .aliases
        .insert(alias.to_owned(), target.to_owned());
    scenario
}

pub(super) fn with_permissions(mut scenario: Scenario, permissions: Option<&[&str]>) -> Scenario {
    scenario.team.permissions = permissions.map(names);
    scenario
}

pub(super) fn blocked(mut scenario: Scenario) -> Scenario {
    scenario.team.blocked = true;
    scenario
}

fn membership_input(allowed: &[&str]) -> MembershipInput {
    MembershipInput {
        user_id: "user-1".to_owned(),
        team_id: "team-1".to_owned(),
        allowed: Some(names(allowed)),
    }
}

pub(super) fn with_membership(mut scenario: Scenario, allowed: &[&str]) -> Scenario {
    scenario.membership = Some(membership_input(allowed));
    scenario
}

pub(super) fn with_organization(mut scenario: Scenario, models: &[&str]) -> Scenario {
    let organization = OrganizationInput {
        organization_id: "org-1".to_owned(),
        models: names(models),
    };
    scenario.team.organization_id = Some(organization.organization_id.clone());
    scenario.organization = Some(organization);
    scenario
}

pub(super) fn with_project_caller(mut scenario: Scenario) -> Scenario {
    scenario.caller = obj(PROJECT_CALLER);
    scenario
}

pub(super) fn with_organization_id(mut scenario: Scenario) -> Scenario {
    scenario.team.organization_id = Some("org-1".to_owned());
    scenario
}

pub(super) fn with_project(
    mut scenario: Scenario,
    team_id: Option<&str>,
    blocked: bool,
    models: &[&str],
) -> Scenario {
    let project = ProjectInput {
        project_id: "project-1".to_owned(),
        team_id: team_id.map(str::to_owned),
        blocked,
        models: names(models),
    };
    scenario.caller = obj(PROJECT_CALLER);
    scenario.project = Some(project);
    scenario
}

pub(super) fn with_failure(mut scenario: Scenario, failure: FailureInput) -> Scenario {
    scenario.failure = failure;
    scenario
}

pub(super) fn without_database(mut scenario: Scenario) -> Scenario {
    scenario.objects = false;
    scenario
}

pub(super) fn refused(status: u16, message: &str) -> Expect {
    Expect::Exact(Box::new(Outcome::Failed {
        error: ErrorView {
            status,
            message: message.to_owned(),
            error_type: None,
            param: None,
            code: None,
        },
    }))
}

pub(super) fn granted(text: &str) -> Expect {
    let grant: GrantView = serde_json::from_str(text).unwrap();
    Expect::Exact(Box::new(Outcome::Ok { grant }))
}
