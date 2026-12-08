#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::member_router_writes::fixtures::scenario::input::{
    MembershipInput, ModelInput, OrganizationInput, ProjectInput, TeamInput,
};
use betterlite_server_management::member_router_writes::fixtures::scenario::outcome::ErrorView;
use rstest::rstest;
use tokio::time::timeout;

use super::{FailureInput, Outcome, Scenario, run_scenario};

const MANAGE: &str = "/auto_router/manage";
const ACTOR: &str = r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1"}"#;
const SIMPLE_TIERS: &str = r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#;
const PAUSE: Duration = Duration::from_millis(50);
const IDENTITY: &str = "Member auto-routers require authenticated team access";
const FOREIGN: &str = "This auto-router belongs to a different team";
const NO_DATABASE: &str = "Cannot verify auto-router model access without a database";
const TEAM_GONE: &str = "The auto-router team no longer exists";
const TEAM_UNAVAILABLE: &str =
    "Team doesn't exist in db. Team=team-1. Create team via `/team/new` call.";
const REVOKED: &str = "You are no longer a member of this auto-router's team";
const BLOCKED: &str = "This auto router's team is blocked.";
const INVALID_CONFIG: &str = "The member auto-router configuration is invalid";
const ORGANIZATION_UNAVAILABLE: &str = "The auto router's organization is unavailable.";
const PROJECT_UNAVAILABLE: &str = "The auto router's project is unavailable.";
const MEMBERSHIP_READ: &str = "the auto-router's team membership could not be read";
const ORGANIZATION_READ: &str = "the auto-router's organization could not be read";
const PROJECT_READ: &str = "the auto-router's project could not be read";
const MISSING_TARGET: &str = "Auto-router target 'missing-model' must be a configured model.";
const MISSING_DEFAULT: &str = "Auto-router target 'missing-default' must be a configured model.";
const CONFIG_ROOT: &str = "Invalid member auto-router configuration at mystery.";
const PROJECT_CALLER: &str = r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1","project_id":"project-1"}"#;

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
    scenario.request_kwargs = actor_kwargs(PROJECT_CALLER);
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

const fn refusal(status: u16, message: &'static str) -> Expect {
    Expect::Refusal(status, message)
}

const fn denial(error_type: &'static str) -> Expect {
    Expect::Denial(403, error_type, "router-target")
}

fn assert_ok(outcome: Outcome) {
    match outcome {
        Outcome::Ok => {}
        Outcome::Failed { error } => panic!("expected an allowed inference, got {error:?}"),
    }
}

fn assert_refusal(outcome: Outcome, status: u16, message: &str) {
    let Outcome::Failed { error } = outcome else {
        panic!("expected a refusal");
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
    let Outcome::Failed { error } = outcome else {
        panic!("expected a denial");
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

// identity, the database, the team row, membership, the configuration, the object rows and denials
#[rstest]
#[case::caller_from_another_team(
    with_actor(
        simple_world(),
        r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-2"}"#,
    ),
    refusal(403, FOREIGN)
)]
#[case::a_caller_without_a_team(
    with_actor(simple_world(), r#"{"user_id":"user-1","user_role":"internal_user"}"#,),
    refusal(403, FOREIGN)
)]
#[case::a_member_router_without_a_team_id(
    with_info(simple_world(), obj(r#"{"member_auto_router": true}"#),),
    refusal(403, IDENTITY)
)]
#[case::a_member_router_with_an_empty_team_id(
    with_info(simple_world(), obj(r#"{"member_auto_router": true, "team_id": ""}"#),),
    refusal(403, IDENTITY)
)]
#[case::a_member_router_with_a_numeric_team_id(
    with_info(simple_world(), obj(r#"{"member_auto_router": true, "team_id": 7}"#),),
    refusal(403, IDENTITY)
)]
#[case::request_kwargs_without_metadata(
    {
        let mut scenario = simple_world();
        scenario.request_kwargs = obj(r#"{}"#);
        scenario
    },
    refusal(403, IDENTITY),
)]
#[case::request_kwargs_without_the_actor(
    {
        let mut scenario = simple_world();
        scenario.request_kwargs = obj(r#"{"metadata": {}}"#);
        scenario
    },
    refusal(403, IDENTITY),
)]
#[case::metadata_that_is_not_an_object(
    {
        let mut scenario = simple_world();
        scenario.request_kwargs = obj(r#"{"metadata": "x"}"#);
        scenario
    },
    refusal(403, IDENTITY),
)]
#[case::a_non_object_litellm_metadata_wins_over_a_valid_metadata(
    {
        let mut scenario = simple_world();
        scenario.request_kwargs = obj(
            r#"{"litellm_metadata": "x", "metadata": {"user_api_key_auth": {"user_id": "user-1", "user_role": "internal_user", "team_id": "team-1"}}}"#,
        );
        scenario
    },
    refusal(403, IDENTITY),
)]
#[case::a_member_router_without_a_database(
    {
        let mut scenario = simple_world();
        scenario.database = false;
        scenario
    },
    refusal(503, NO_DATABASE),
)]
#[case::a_member_router_without_a_database_or_a_configuration(
    {
        let mut scenario = with_params(simple_world(), obj(r#"{"model": "auto_router/complexity_router"}"#));
        scenario.database = false;
        scenario
    },
    refusal(503, NO_DATABASE),
)]
#[case::a_foreign_team_before_the_database_check(
    {
        let mut scenario = with_actor(
            simple_world(),
            r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-2"}"#,
        );
        scenario.database = false;
        scenario
    },
    refusal(403, FOREIGN),
)]
#[case::a_proxy_admin_who_is_not_a_team_member(
    with_actor(
        simple_world(),
        r#"{"user_id":"outsider","user_role":"proxy_admin","team_id":"team-1"}"#,
    ),
    Expect::Ok
)]
#[case::an_absent_team(
    {
        let mut scenario = simple_world();
        scenario.failure = FailureInput::TeamNotFound;
        scenario
    },
    refusal(403, TEAM_GONE),
)]
#[case::an_unreadable_team(
    {
        let mut scenario = simple_world();
        scenario.failure = FailureInput::TeamUnavailable;
        scenario
    },
    refusal(404, TEAM_UNAVAILABLE),
)]
#[case::a_member_who_left_the_team(
    {
        let mut scenario = simple_world();
        scenario.team = team_input(&["gpt-4o-mini", "router-target"], &[]);
        scenario
    },
    refusal(403, REVOKED),
)]
#[case::a_member_with_an_empty_user_id(
    with_actor(
        simple_world(),
        r#"{"user_id":"","user_role":"internal_user","team_id":"team-1"}"#,
    ),
    refusal(403, REVOKED)
)]
#[case::a_member_with_an_empty_user_id_the_team_lists(
    {
        let mut scenario = simple_world();
        scenario.team = team_input(&["gpt-4o-mini", "router-target"], &["", "user-1"]);
        scenario.request_kwargs = actor_kwargs(
            r#"{"user_id":"","user_role":"internal_user","team_id":"team-1"}"#,
        );
        scenario
    },
    refusal(403, REVOKED)
)]
#[case::a_revoked_member_of_a_blocked_team(
    {
        let mut scenario = simple_world();
        scenario.team = team_input(&["gpt-4o-mini", "router-target"], &[]);
        scenario.team.blocked = true;
        scenario
    },
    refusal(403, REVOKED),
)]
#[case::a_blocked_team(
    {
        let mut scenario = simple_world();
        scenario.team.blocked = true;
        scenario
    },
    refusal(403, BLOCKED),
)]
#[case::a_blocked_team_before_the_configuration(
    {
        let mut scenario = with_params(simple_world(), obj(r#"{"model": "auto_router/complexity_router"}"#));
        scenario.team.blocked = true;
        scenario
    },
    refusal(403, BLOCKED),
)]
#[case::a_deployment_without_litellm_params(
    {
        let mut scenario = simple_world();
        scenario.deployment = Some(obj(
            r#"{"model_name": "my-router", "model_info": {"member_auto_router": true, "team_id": "team-1"}}"#,
        ));
        scenario
    },
    refusal(403, INVALID_CONFIG),
)]
#[case::a_deployment_without_a_configuration(
    with_params(simple_world(), obj(r#"{"model": "auto_router/complexity_router"}"#)),
    refusal(403, INVALID_CONFIG)
)]
#[case::a_configuration_that_is_not_an_object(
    with_params(
        simple_world(),
        obj(r#"{"model": "auto_router/complexity_router", "complexity_router_config": "x"}"#),
    ),
    refusal(403, INVALID_CONFIG)
)]
#[case::a_configuration_with_an_unknown_key(
    world(obj(r#"{"mystery": 1, "tiers": {"SIMPLE": "gpt-4o-mini"}}"#), None),
    refusal(400, CONFIG_ROOT)
)]
#[case::a_member_router_whose_organization_is_absent(
    {
        let mut scenario = simple_world();
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario
    },
    refusal(403, ORGANIZATION_UNAVAILABLE),
)]
#[case::a_member_router_whose_project_is_absent(
    with_project_caller(simple_world()),
    refusal(403, PROJECT_UNAVAILABLE)
)]
#[case::a_member_router_whose_project_belongs_to_another_team(
    {
        let mut scenario = with_project_caller(simple_world());
        scenario.project = Some(ProjectInput {
            project_id: "project-1".to_owned(),
            team_id: Some("team-2".to_owned()),
            blocked: false,
            models: Vec::new(),
        });
        scenario
    },
    refusal(403, PROJECT_UNAVAILABLE),
)]
#[case::a_member_router_whose_project_is_blocked(
    {
        let mut scenario = with_project_caller(simple_world());
        scenario.project = Some(ProjectInput {
            project_id: "project-1".to_owned(),
            team_id: Some("team-1".to_owned()),
            blocked: true,
            models: Vec::new(),
        });
        scenario
    },
    refusal(403, PROJECT_UNAVAILABLE),
)]
#[case::a_member_router_with_an_unreadable_organization(
    {
        let mut scenario = simple_world();
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario.failure = FailureInput::Organization;
        scenario
    },
    Expect::Internal(ORGANIZATION_READ),
)]
#[case::a_member_router_with_an_unreadable_project(
    {
        let mut scenario = with_project_caller(simple_world());
        scenario.failure = FailureInput::Project;
        scenario
    },
    Expect::Internal(PROJECT_READ),
)]
#[case::a_member_router_with_an_unreadable_membership(
    {
        let mut scenario = simple_world();
        scenario.failure = FailureInput::Membership;
        scenario
    },
    Expect::Internal(MEMBERSHIP_READ),
)]
#[case::a_member_router_whose_membership_read_hangs(
    {
        let mut scenario = simple_world();
        scenario.failure = FailureInput::Pending;
        scenario
    },
    Expect::Cancelled,
)]
#[case::a_tier_target_that_is_not_configured(
    world(obj(r#"{"tiers": {"SIMPLE": "missing-model"}}"#), Some("gpt-4o-mini"),),
    refusal(400, MISSING_TARGET)
)]
#[case::a_default_model_that_is_not_configured(
    world(obj(SIMPLE_TIERS), Some("missing-default")),
    refusal(400, MISSING_DEFAULT)
)]
#[case::a_tier_target_the_team_cannot_call(
    {
        let mut scenario = world(obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#), None);
        scenario.team = team_input(&["gpt-4o-mini"], &["user-1"]);
        scenario
    },
    denial("team_model_access_denied"),
)]
#[case::a_tier_target_the_member_budget_denies(
    {
        let mut scenario = world(obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#), None);
        scenario.membership = Some(MembershipInput {
            user_id: "user-1".to_owned(),
            team_id: "team-1".to_owned(),
            allowed: Some(names(&["gpt-4o-mini"])),
        });
        scenario
    },
    denial("team_model_access_denied"),
)]
#[case::a_tier_target_the_organization_denies(
    {
        let mut scenario = world(obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#), None);
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario.organization = Some(OrganizationInput {
            organization_id: "org-1".to_owned(),
            models: names(&["gpt-4o-mini"]),
        });
        scenario
    },
    denial("org_model_access_denied"),
)]
#[case::a_tier_target_the_project_denies(
    {
        let mut scenario = world(obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#), None);
        scenario.request_kwargs = actor_kwargs(PROJECT_CALLER);
        scenario.project = Some(ProjectInput {
            project_id: "project-1".to_owned(),
            team_id: Some("team-1".to_owned()),
            blocked: false,
            models: names(&["gpt-4o-mini"]),
        });
        scenario
    },
    denial("project_model_access_denied"),
)]
#[tokio::test]
async fn auto_router_access_boundaries(#[case] scenario: Scenario, #[case] expected: Expect) {
    match &expected {
        Expect::Internal(message) => {
            let error = Box::pin(run_scenario(&scenario)).await.unwrap_err();
            assert_eq!(error.to_string(), *message);
            return;
        }
        Expect::Cancelled => {
            let pending = Box::pin(timeout(PAUSE, run_scenario(&scenario))).await;
            let _elapsed = pending.expect_err("the pending membership read must time out");
            return;
        }
        Expect::Ok | Expect::Refusal(_, _) | Expect::Denial(_, _, _) => {}
    }
    let outcome = Box::pin(run_scenario(&scenario)).await.unwrap();
    match expected {
        Expect::Ok => assert_ok(outcome),
        Expect::Refusal(status, message) => assert_refusal(outcome, status, message),
        Expect::Denial(status, error_type, model) => {
            assert_denial(outcome, status, error_type, model);
        }
        Expect::Internal(message) => {
            panic!("the read failure was handled before the run: {message}")
        }
        Expect::Cancelled => panic!("the cancellation was handled before the run"),
    }
}
