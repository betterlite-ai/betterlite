use std::time::Duration;

use betterlite_server_inference::auto_router_access::fixtures::scenario::input::{
    FailureInput, Scenario,
};
use betterlite_server_inference::auto_router_access::fixtures::scenario::run::run_scenario;
use betterlite_server_management::member_router_writes::fixtures::scenario::input::{
    MembershipInput, OrganizationInput, ProjectInput,
};
use rstest::rstest;
use tokio::time::timeout;

use super::{
    Expect, SIMPLE_TIERS, actor_kwargs, assert_denial, assert_ok, assert_refusal, denial, names,
    obj, refusal, simple_world, team_input, with_actor, with_info, with_params,
    with_project_caller, world,
};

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
