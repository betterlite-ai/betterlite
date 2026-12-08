#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_inference::auto_router_access::fixtures::scenario::input::{
    FailureInput, Scenario,
};
use betterlite_server_inference::auto_router_access::fixtures::scenario::outcome::Outcome;
use betterlite_server_inference::auto_router_access::fixtures::scenario::run::run_scenario;
use betterlite_server_management::member_router_writes::fixtures::scenario::input::{
    MembershipInput, ModelInput, OrganizationInput, ProjectInput, TeamInput,
};
use betterlite_server_management::member_router_writes::fixtures::scenario::outcome::ErrorView;
use rstest::rstest;

mod boundaries;

const MANAGE: &str = "/auto_router/manage";
const ACTOR: &str = r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1"}"#;
const SIMPLE_TIERS: &str = r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#;

fn obj(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn team_input(models: &[&str], members: &[&str]) -> TeamInput {
    TeamInput {
        team_id: "team-1".to_owned(),
        models: names(models),
        members: names(members),
        permissions: Some(names(&[MANAGE])),
        blocked: false,
        organization_id: None,
        aliases: BTreeMap::new(),
    }
}

fn model(model_name: &str) -> ModelInput {
    ModelInput {
        model_name: model_name.to_owned(),
        model: format!("openai/{model_name}"),
    }
}

fn actor_kwargs(actor: &str) -> JsonObject {
    kwargs_with_actor("metadata", actor)
}

fn kwargs_with_actor(channel: &str, actor: &str) -> JsonObject {
    let mut metadata = JsonObject::new();
    metadata.insert("user_api_key_auth".to_owned(), Json::Object(obj(actor)));
    let mut kwargs = JsonObject::new();
    kwargs.insert(channel.to_owned(), Json::Object(metadata));
    kwargs
}

fn router_info() -> JsonObject {
    obj(r#"{"member_auto_router": true, "team_id": "team-1"}"#)
}

fn router_params(config: JsonObject, default_model: Option<&str>) -> JsonObject {
    let mut params = JsonObject::new();
    params.insert(
        "model".to_owned(),
        Json::Text("auto_router/complexity_router".to_owned()),
    );
    params.insert("complexity_router_config".to_owned(), Json::Object(config));
    if let Some(default) = default_model {
        params.insert(
            "complexity_router_default_model".to_owned(),
            Json::Text(default.to_owned()),
        );
    }
    params
}

fn deployment_body(info: JsonObject, params: JsonObject) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert("model_name".to_owned(), Json::Text("my-router".to_owned()));
    body.insert("litellm_params".to_owned(), Json::Object(params));
    body.insert("model_info".to_owned(), Json::Object(info));
    body
}

fn world(config: JsonObject, default_model: Option<&str>) -> Scenario {
    Scenario {
        request_kwargs: actor_kwargs(ACTOR),
        deployment: Some(deployment_body(
            router_info(),
            router_params(config, default_model),
        )),
        team: team_input(&["gpt-4o-mini", "router-target"], &["user-1"]),
        membership: None,
        organization: None,
        project: None,
        catalog: vec![model("gpt-4o-mini"), model("router-target")],
        failure: FailureInput::None,
        database: true,
    }
}

fn simple_world() -> Scenario {
    world(obj(SIMPLE_TIERS), None)
}

fn with_actor(mut scenario: Scenario, actor: &str) -> Scenario {
    scenario.request_kwargs = actor_kwargs(actor);
    scenario
}

fn with_info(mut scenario: Scenario, info: JsonObject) -> Scenario {
    let params = router_params(obj(SIMPLE_TIERS), None);
    scenario.deployment = Some(deployment_body(info, params));
    scenario
}

fn with_params(mut scenario: Scenario, params: JsonObject) -> Scenario {
    scenario.deployment = Some(deployment_body(router_info(), params));
    scenario
}

fn with_project_caller(mut scenario: Scenario) -> Scenario {
    scenario.request_kwargs = actor_kwargs(
        r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1","project_id":"project-1"}"#,
    );
    scenario
}

fn project_row(models: &[&str], blocked: bool) -> ProjectInput {
    ProjectInput {
        project_id: "project-1".to_owned(),
        team_id: Some("team-1".to_owned()),
        blocked,
        models: names(models),
    }
}

enum Expect {
    Ok,
    Refusal(u16, &'static str),
    Denial(u16, &'static str, &'static str),
    Internal(&'static str),
    Cancelled,
}

fn refusal(status: u16, message: &'static str) -> Expect {
    Expect::Refusal(status, message)
}

fn denial(error_type: &'static str) -> Expect {
    Expect::Denial(403, error_type, "router-target")
}

fn assert_ok(outcome: Outcome) {
    match outcome {
        Outcome::Ok => {}
        Outcome::Failed { error } => panic!("expected an allowed inference, got {error:?}"),
    }
}

fn assert_refusal(outcome: Outcome, status: u16, message: &str) {
    let error = match outcome {
        Outcome::Failed { error } => error,
        Outcome::Ok => panic!("expected a refusal"),
    };
    assert_eq!(
        error,
        ErrorView {
            status,
            message: message.to_owned(),
            error_type: None,
            param: None,
            code: None,
        }
    );
}

fn assert_denial(outcome: Outcome, status: u16, error_type: &str, model: &str) {
    let error = match outcome {
        Outcome::Failed { error } => error,
        Outcome::Ok => panic!("expected a denial"),
    };
    assert_eq!(error.status, status);
    assert_eq!(error.error_type.as_deref(), Some(error_type));
    assert_eq!(error.param.as_deref(), Some("model"));
    assert_eq!(error.code.as_deref(), Some("403"));
    assert!(error.message.contains(model));
}

// the deployment gate, the metadata channel and the allowed member, admin, object and dependency paths
#[rstest]
#[case::a_deployment_without_model_info(
    {
        let mut scenario = simple_world();
        let mut deployment = obj(r#"{"model_name": "my-router"}"#);
        deployment.insert(
            "litellm_params".to_owned(),
            Json::Object(router_params(obj(SIMPLE_TIERS), None)),
        );
        scenario.deployment = Some(deployment);
        scenario
    },
    Expect::Ok,
)]
#[case::a_deployment_whose_model_info_is_not_an_object(
    {
        let mut scenario = simple_world();
        let mut deployment = obj(r#"{"model_name": "my-router"}"#);
        deployment.insert(
            "litellm_params".to_owned(),
            Json::Object(router_params(obj(SIMPLE_TIERS), None)),
        );
        deployment.insert("model_info".to_owned(), Json::Text("x".to_owned()));
        scenario.deployment = Some(deployment);
        scenario
    },
    Expect::Ok,
)]
#[case::a_deployment_with_an_empty_model_info(
    {
        let mut scenario = simple_world();
        let params = router_params(obj(SIMPLE_TIERS), None);
        scenario.deployment = Some(deployment_body(obj("{}"), params));
        scenario
    },
    Expect::Ok,
)]
#[case::a_deployment_that_is_not_a_member_auto_router(
    with_info(simple_world(), obj(r#"{"team_id": "team-1"}"#)),
    Expect::Ok
)]
#[case::a_deployment_whose_flag_is_false(
    with_info(
        simple_world(),
        obj(r#"{"member_auto_router": false, "team_id": "team-1"}"#),
    ),
    Expect::Ok
)]
#[case::a_deployment_whose_flag_is_not_a_boolean(
    with_info(
        simple_world(),
        obj(r#"{"member_auto_router": 1, "team_id": "team-1"}"#),
    ),
    Expect::Ok
)]
#[case::a_member_router_without_a_deployment_row(
    {
        let mut scenario = simple_world();
        scenario.deployment = None;
        scenario
    },
    Expect::Ok,
)]
#[case::a_member_router_for_a_team_member(simple_world(), Expect::Ok)]
#[case::a_member_router_for_a_proxy_admin_from_another_team(
    with_actor(
        simple_world(),
        r#"{"user_id":"user-1","user_role":"proxy_admin","team_id":"team-2"}"#,
    ),
    Expect::Ok
)]
#[case::a_member_router_through_the_litellm_metadata_channel(
    {
        let mut scenario = simple_world();
        scenario.request_kwargs = kwargs_with_actor("litellm_metadata", ACTOR);
        scenario.request_kwargs.insert(
            "metadata".to_owned(),
            Json::Object(obj(
                r#"{"user_api_key_auth": {"user_id": "user-1", "user_role": "internal_user", "team_id": "team-2"}}"#,
            )),
        );
        scenario
    },
    Expect::Ok,
)]
#[case::a_member_router_for_a_caller_without_a_user_id(
    with_actor(simple_world(), r#"{"user_role":"internal_user","team_id":"team-1"}"#,),
    Expect::Ok
)]
#[case::a_member_router_with_a_budget_row_that_allows_every_model(
    {
        let mut scenario = simple_world();
        scenario.membership = Some(MembershipInput {
            user_id: "user-1".to_owned(),
            team_id: "team-1".to_owned(),
            allowed: Some(Vec::new()),
        });
        scenario
    },
    Expect::Ok,
)]
#[case::a_member_router_with_an_organization_and_a_project(
    {
        let mut scenario = with_project_caller(simple_world());
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario.organization = Some(OrganizationInput {
            organization_id: "org-1".to_owned(),
            models: names(&["gpt-4o-mini"]),
        });
        scenario.project = Some(project_row(&["gpt-4o-mini"], false));
        scenario
    },
    Expect::Ok,
)]
#[case::a_member_router_with_an_llm_classifier(
    {
        let mut scenario = world(
            obj(r#"{
                "classifier_type": "llm",
                "classifier_llm_config": {"model": "classifier-model"},
                "tiers": {"SIMPLE": "gpt-4o-mini"}
            }"#),
            None,
        );
        scenario.team.models.push("classifier-model".to_owned());
        scenario.catalog.push(model("classifier-model"));
        scenario
    },
    Expect::Ok,
)]
#[case::a_member_router_with_a_configured_default_model(
    world(obj(SIMPLE_TIERS), Some("router-target")),
    Expect::Ok
)]
#[case::a_member_router_with_a_numeric_default_model(
    with_params(
        simple_world(),
        obj(
            r#"{
            "model": "auto_router/complexity_router",
            "complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}},
            "complexity_router_default_model": 7
        }"#
        ),
    ),
    Expect::Ok
)]
#[case::a_member_router_with_a_key_that_allows_the_target(
    {
        let mut scenario = simple_world();
        scenario.request_kwargs = actor_kwargs(
            r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1","models":["gpt-4o-mini"]}"#,
        );
        scenario
    },
    Expect::Ok,
)]
#[case::a_member_router_whose_tier_target_the_key_cannot_call(
    {
        let mut scenario = world(obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#), None);
        scenario.request_kwargs = actor_kwargs(
            r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1","models":["gpt-4o-mini"]}"#,
        );
        scenario
    },
    denial("key_model_access_denied"),
)]
#[tokio::test]
async fn auto_router_access_behaviors(#[case] scenario: Scenario, #[case] expected: Expect) {
    let outcome = Box::pin(run_scenario(&scenario)).await.unwrap();
    match expected {
        Expect::Ok => assert_ok(outcome),
        Expect::Refusal(status, message) => assert_refusal(outcome, status, message),
        Expect::Denial(status, error_type, model) => {
            assert_denial(outcome, status, error_type, model);
        }
        Expect::Internal(message) => {
            panic!("the behavior table expects no read failure: {message}")
        }
        Expect::Cancelled => panic!("the behavior table expects no cancellation"),
    }
}
