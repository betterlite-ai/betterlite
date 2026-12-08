#![cfg(test)]

use std::time::Duration;

use rstest::rstest;
use tokio::time::timeout;

use crate::member_router_writes::fixtures::scenario::input::{FailureInput, Scenario, WriteInput};
use crate::member_router_writes::fixtures::scenario::outcome::Outcome;
use crate::member_router_writes::fixtures::scenario::run::run_scenario;

use super::support::{
    Expect, SIMPLE, blocked, create, obj, refused, stored, stored_by, stored_public, stored_with,
    update, with_caller, with_catalog, with_failure, with_membership, with_organization,
    with_organization_id, with_permissions, with_project, with_project_caller, with_team,
    with_updated_at, without_database, world,
};

const PAUSE: Duration = Duration::from_secs(2);
const TEAM_DENIED: &str = "This team does not allow you to manage your own auto routers.";
const BAD_NAME: &str =
    "Choose a non-empty auto-router name without wildcards or internal prefixes.";
const RESTRICTED: &str = "Team members may change only auto-router configuration.";
const NOT_COMPLEXITY: &str = "Team members may manage only complexity auto routers.";
const CONFIG_REQUIRED: &str = "A complexity_router_config is required.";
const OWNERSHIP: &str = "Team members cannot change model ownership or administrative settings.";
const RENAME: &str = "Team members cannot rename an auto router.";
const NOT_OWNER: &str = "Team members can update only their own auto routers.";
const ORGANIZATION_UNAVAILABLE: &str = "The auto router's organization is unavailable.";
const PROJECT_UNAVAILABLE: &str = "The auto router's project is unavailable.";
const NO_DATABASE: &str = "Cannot verify auto-router model access without a database";
const MEMBERSHIP_READ: &str = "the team membership could not be read";
const ORGANIZATION_READ: &str = "the organization row could not be read";
const PROJECT_READ: &str = "the project row could not be read";
const ROW_READ: &str = "the stored model row could not be read";
const MISSING_TARGET: &str = "Auto-router target 'missing-model' must be a configured model.";
const STRATEGY_TARGET: &str = "Auto-router target 'router-target' must be a configured model.";
const MODEL_FIELD: &str = "litellm_params.model does not have the type this request field accepts";
const NAME_FIELD: &str = "model_name does not have the type this request field accepts";
const DEFAULT_MODEL_FIELD: &str = "litellm_params.complexity_router_default_model does not have the type this request field accepts";
const INFO_FIELD: &str = "model_info does not have the type this request field accepts";
const INFO_TEAM_FIELD: &str =
    "model_info.team_id does not have the type this request field accepts";
const INFO_ID_FIELD: &str = "model_info.id does not have the type this request field accepts";
const MISSING_DEFAULT: &str = "Auto-router target 'missing-default' must be a configured model.";
const CONFIG_ROOT: &str = "Invalid member auto-router configuration at .";

#[rstest]
#[case::create_from_a_proxy_admin(
    with_caller(
        world(create("my-router", SIMPLE, None)),
        r#"{"user_id":"user-1","user_role":"proxy_admin","team_id":"team-1"}"#,
    ),
    refused(403, TEAM_DENIED)
)]
#[case::create_for_a_caller_without_a_user_id(
    with_caller(
        world(create("my-router", SIMPLE, None)),
        r#"{"user_role":"internal_user","team_id":"team-1"}"#,
    ),
    refused(403, TEAM_DENIED)
)]
#[case::create_for_a_caller_from_another_team(
    with_caller(
        world(create("my-router", SIMPLE, None)),
        r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-2"}"#,
    ),
    refused(403, TEAM_DENIED)
)]
#[case::create_when_the_caller_is_not_a_member(
    with_team(
        world(create("my-router", SIMPLE, None)),
        &["gpt-4o-mini", "router-target"],
        &["user-2"],
    ),
    refused(403, TEAM_DENIED),
)]
#[case::create_when_the_team_has_no_members(
    with_team(
        world(create("my-router", SIMPLE, None)),
        &["gpt-4o-mini", "router-target"],
        &[],
    ),
    refused(403, TEAM_DENIED),
)]
#[case::create_without_the_manage_permission(
    with_permissions(
        world(create("my-router", SIMPLE, None)),
        Some(&["/other/permission"]),
    ),
    refused(403, TEAM_DENIED),
)]
#[case::create_with_an_empty_permission_list(
    with_permissions(world(create("my-router", SIMPLE, None)), Some(&[])),
    refused(403, TEAM_DENIED),
)]
#[case::create_when_the_team_permissions_are_unset(
    with_permissions(world(create("my-router", SIMPLE, None)), None),
    refused(403, TEAM_DENIED)
)]
#[case::create_for_a_blocked_team(
    blocked(world(create("my-router", SIMPLE, None))),
    refused(403, TEAM_DENIED)
)]
#[case::create_with_an_empty_name(world(create("", SIMPLE, None)), refused(400, BAD_NAME))]
#[case::create_with_a_padded_name(
    world(create(" my-router", SIMPLE, None)),
    refused(400, BAD_NAME)
)]
#[case::create_with_a_wildcard_name(
    world(create("my*router", SIMPLE, None)),
    refused(400, BAD_NAME)
)]
#[case::create_with_an_internal_prefix(
    world(create("model_name_router", SIMPLE, None)),
    refused(400, BAD_NAME)
)]
#[case::create_with_an_extra_top_level_field(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}}},"model_info":{"team_id":"team-1"},"blocked":false}"#),
    }),
    refused(403, RESTRICTED),
)]
#[case::create_without_litellm_params(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","model_info":{"team_id":"team-1"}}"#),
    }),
    refused(403, RESTRICTED),
)]
#[case::create_with_an_extra_parameter(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}},"api_base":"http://localhost"},"model_info":{"team_id":"team-1"}}"#),
    }),
    refused(403, RESTRICTED),
)]
#[case::create_a_model_that_is_not_a_complexity_router(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"gpt-4o","complexity_router_config":{}},"model_info":{"team_id":"team-1"}}"#),
    }),
    refused(403, NOT_COMPLEXITY),
)]
#[case::create_without_a_model(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"complexity_router_config":{}},"model_info":{"team_id":"team-1"}}"#),
    }),
    refused(400, MODEL_FIELD),
)]
#[case::create_with_a_numeric_model(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":7,"complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}}},"model_info":{"team_id":"team-1"}}"#),
    }),
    refused(400, MODEL_FIELD)
)]
#[case::create_with_a_numeric_name(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":7,"litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}}},"model_info":{"team_id":"team-1"}}"#),
    }),
    refused(400, NAME_FIELD)
)]
#[case::create_with_a_text_model_info(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}}},"model_info":"x"}"#),
    }),
    refused(400, INFO_FIELD)
)]
#[case::create_with_a_numeric_info_team(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}}},"model_info":{"team_id":7}}"#),
    }),
    refused(400, INFO_TEAM_FIELD)
)]
#[case::create_with_a_boolean_info_id(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}}},"model_info":{"id":true}}"#),
    }),
    refused(400, INFO_ID_FIELD)
)]
#[case::create_with_a_numeric_default_model(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}},"complexity_router_default_model":7},"model_info":{"team_id":"team-1"}}"#),
    }),
    refused(400, DEFAULT_MODEL_FIELD)
)]
#[case::create_with_an_unconfigured_default_model(
    world(create("my-router", SIMPLE, Some("missing-default"))),
    refused(400, MISSING_DEFAULT)
)]
#[case::create_with_a_target_the_key_cannot_call(
    with_caller(
        world(create(
            "my-router",
            r#"{"tiers": {"SIMPLE": "router-target"}}"#,
            None,
        )),
        r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1","models":["gpt-4o-mini"]}"#,
    ),
    Expect::Denial("key_model_access_denied", "router-target"),
)]
#[case::create_without_a_configuration(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router"},"model_info":{"team_id":"team-1"}}"#),
    }),
    refused(400, CONFIG_REQUIRED),
)]
#[case::create_with_a_null_configuration(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":null},"model_info":{"team_id":"team-1"}}"#),
    }),
    refused(400, CONFIG_REQUIRED),
)]
#[case::create_with_a_configuration_of_the_wrong_type(
    world(create("my-router", "[]", None)),
    refused(
        400,
        "complexity_router_config does not have the type this request field accepts",
    )
)]
#[case::create_with_an_unknown_configuration_key(
    world(create("my-router", r#"{"mystery": 1}"#, None)),
    refused(400, "Invalid member auto-router configuration at mystery.")
)]
#[case::create_with_an_out_of_range_generation_setting(
    world(create(
        "my-router",
        r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}, "temperature": 3.0}"#,
        None,
    )),
    refused(400, "Invalid member auto-router configuration at temperature.")
)]
#[case::create_with_an_llm_classifier_and_no_config(
    world(create("my-router", r#"{"classifier_type": "llm"}"#, None)),
    refused(400, CONFIG_ROOT)
)]
#[case::create_with_semantic_matching_and_no_embedding_model(
    world(create(
        "my-router",
        r#"{"semantic_keyword_matching": true, "keyword_tier_rules": [], "tiers": {"SIMPLE": "gpt-4o-mini"}}"#,
        None,
    )),
    refused(400, CONFIG_ROOT),
)]
#[case::create_with_a_restricted_model_info_field(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}}},"model_info":{"team_id":"team-1","db_model":true}}"#),
    }),
    refused(403, OWNERSHIP),
)]
#[case::create_with_a_foreign_team_info(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"gpt-4o-mini"}}},"model_info":{"team_id":"team-2"}}"#),
    }),
    refused(403, OWNERSHIP),
)]
#[case::update_another_members_router(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        stored_by(r#"{"id":"router-1","team_id":"team-1"}"#, "user-2"),
    )),
    refused(403, NOT_OWNER)
)]
#[case::update_with_a_restricted_model_info_field(
    world(update(
        obj(r#"{"litellm_params": {}, "model_info": {"db_model": true}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(403, OWNERSHIP)
)]
#[case::update_with_a_foreign_team_info(
    world(update(
        obj(r#"{"litellm_params": {}, "model_info": {"team_id": "team-2"}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(403, OWNERSHIP)
)]
#[case::update_with_another_rows_model_id(
    world(update(
        obj(r#"{"litellm_params": {}, "model_info": {"id": "router-2"}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(403, OWNERSHIP)
)]
#[case::update_a_stored_row_that_has_no_model_id(
    world(update(
        obj(r#"{"litellm_params": {}, "model_info": {"team_id": "team-1"}}"#),
        stored(r#"{"team_id":"team-1"}"#),
    )),
    refused(403, OWNERSHIP)
)]
#[case::update_with_a_blocked_flag(
    world(update(
        obj(r#"{"litellm_params": {}, "blocked": true}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(403, RESTRICTED)
)]
#[case::update_with_an_extra_parameter(
    world(update(
        obj(r#"{"litellm_params": {"api_base": "http://localhost"}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(403, RESTRICTED)
)]
#[case::update_without_litellm_params(
    world(update(
        obj(r#"{"model_name": "my-router"}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(403, RESTRICTED)
)]
#[case::update_with_a_numeric_model(
    world(update(
        obj(r#"{"litellm_params": {"model": 7}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(400, MODEL_FIELD)
)]
#[case::update_with_a_numeric_name(
    world(update(
        obj(r#"{"model_name": 7, "litellm_params": {}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(400, NAME_FIELD)
)]
#[case::update_with_a_text_model_info(
    world(update(
        obj(r#"{"litellm_params": {}, "model_info": "x"}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(400, INFO_FIELD)
)]
#[case::update_with_a_numeric_default_model(
    world(update(
        obj(r#"{"litellm_params": {"complexity_router_default_model": 7}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(400, DEFAULT_MODEL_FIELD)
)]
#[case::update_to_another_model(
    world(update(
        obj(r#"{"litellm_params": {"model": "gpt-4o"}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(403, NOT_COMPLEXITY)
)]
#[case::update_a_stored_model_that_is_not_a_complexity_router(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        stored_with(
            "auto_router/quality_router",
            r#"{"id":"router-1","team_id":"team-1"}"#,
        ),
    )),
    refused(403, NOT_COMPLEXITY)
)]
#[case::update_the_router_name(
    world(update(
        obj(r#"{"model_name": "other-router", "litellm_params": {}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(403, RENAME)
)]
#[case::update_a_stored_row_with_an_empty_public_name(
    world(update(obj(r#"{"litellm_params": {}}"#), stored_public(""),)),
    refused(400, BAD_NAME)
)]
#[case::update_a_stored_row_without_a_configuration(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        obj(r#"{"model_name":"my-router","litellm_params":{"model":"auto_router/complexity_router"},"model_info":{"id":"router-1","team_id":"team-1"},"created_by":"user-1"}"#),
    )),
    refused(400, CONFIG_REQUIRED),
)]
#[case::update_with_an_unknown_configuration_key(
    world(update(
        obj(r#"{"litellm_params": {"complexity_router_config": {"mystery": 1}}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    refused(400, "Invalid member auto-router configuration at mystery.")
)]
#[case::update_a_row_with_an_unreadable_timestamp(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        with_updated_at(stored(r#"{"id":"router-1","team_id":"team-1"}"#), "not-a-timestamp",),
    )),
    Expect::Internal(ROW_READ)
)]
#[case::update_a_row_without_a_model_name(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        obj(r#"{"litellm_params": {}, "model_info": {}, "created_by": "user-1"}"#),
    )),
    refused(400, NAME_FIELD)
)]
#[case::create_with_a_target_that_is_not_configured(
    world(create(
        "my-router",
        r#"{"tiers": {"SIMPLE": "missing-model"}}"#,
        Some("gpt-4o-mini"),
    )),
    refused(400, MISSING_TARGET)
)]
#[case::create_with_a_target_that_is_another_strategy_router(
    with_catalog(
        world(create(
            "my-router",
            r#"{"tiers": {"SIMPLE": "router-target"}}"#,
            None,
        )),
        &[
            ("gpt-4o-mini", "openai/gpt-4o-mini"),
            ("router-target", "auto_router/quality_router"),
        ],
    ),
    refused(400, STRATEGY_TARGET),
)]
#[case::create_with_a_tier_the_team_cannot_reach(
    with_catalog(
        world(create(
            "my-router",
            r#"{"tiers": {"SIMPLE": "unlisted-model"}}"#,
            None,
        )),
        &[
            ("gpt-4o-mini", "openai/gpt-4o-mini"),
            ("router-target", "openai/router-target"),
            ("unlisted-model", "openai/unlisted-model"),
        ],
    ),
    Expect::Denial("team_model_access_denied", "unlisted-model"),
)]
#[case::create_with_a_tier_the_member_budget_denies(
    with_membership(
        world(create(
            "my-router",
            r#"{"tiers": {"SIMPLE": "router-target"}}"#,
            None,
        )),
        &["gpt-4o-mini"],
    ),
    Expect::Denial("team_model_access_denied", "router-target"),
)]
#[case::create_with_a_tier_the_organization_denies(
    with_organization(
        world(create(
            "my-router",
            r#"{"tiers": {"SIMPLE": "router-target"}}"#,
            None,
        )),
        &["gpt-4o-mini"],
    ),
    Expect::Denial("org_model_access_denied", "router-target"),
)]
#[case::create_with_a_tier_the_project_denies(
    with_project(
        world(create(
            "my-router",
            r#"{"tiers": {"SIMPLE": "router-target"}}"#,
            None,
        )),
        Some("team-1"),
        false,
        &["gpt-4o-mini"],
    ),
    Expect::Denial("project_model_access_denied", "router-target"),
)]
#[case::create_with_a_missing_organization(
    with_organization_id(world(create("my-router", SIMPLE, None))),
    refused(403, ORGANIZATION_UNAVAILABLE)
)]
#[case::create_with_a_missing_project(
    with_project_caller(world(create("my-router", SIMPLE, None))),
    refused(403, PROJECT_UNAVAILABLE)
)]
#[case::create_with_a_project_of_another_team(
    with_project(
        world(create("my-router", SIMPLE, None)),
        Some("team-2"),
        false,
        &["gpt-4o-mini"],
    ),
    refused(403, PROJECT_UNAVAILABLE),
)]
#[case::create_with_a_blocked_project(
    with_project(
        world(create("my-router", SIMPLE, None)),
        Some("team-1"),
        true,
        &["gpt-4o-mini"],
    ),
    refused(403, PROJECT_UNAVAILABLE),
)]
#[case::create_without_a_database(
    without_database(world(create("my-router", SIMPLE, None))),
    refused(503, NO_DATABASE)
)]
#[case::create_when_the_membership_cannot_be_read(
    with_failure(world(create("my-router", SIMPLE, None)), FailureInput::Membership,),
    Expect::Internal(MEMBERSHIP_READ)
)]
#[case::create_when_the_organization_cannot_be_read(
    with_failure(
        with_organization(world(create("my-router", SIMPLE, None)), &["gpt-4o-mini"]),
        FailureInput::Organization,
    ),
    Expect::Internal(ORGANIZATION_READ),
)]
#[case::create_when_the_project_cannot_be_read(
    with_failure(
        with_project(
            world(create("my-router", SIMPLE, None)),
            Some("team-1"),
            false,
            &["gpt-4o-mini"],
        ),
        FailureInput::Project,
    ),
    Expect::Internal(PROJECT_READ),
)]
#[tokio::test]
async fn member_router_writes_refusals(#[case] scenario: Scenario, #[case] expected: Expect) {
    let run = Box::pin(timeout(PAUSE, run_scenario(&scenario)))
        .await
        .expect("the scenario finished within the pause");
    match expected {
        Expect::Exact(wanted) => assert_eq!(run.unwrap(), *wanted),
        Expect::Denial(error_type, denied_model) => {
            let outcome = run.unwrap();
            let Outcome::Failed { error } = outcome else {
                panic!("expected a denial");
            };
            assert_eq!(error.status, 403);
            assert_eq!(error.error_type.as_deref(), Some(error_type));
            assert_eq!(error.param.as_deref(), Some("model"));
            assert_eq!(error.code.as_deref(), Some("403"));
            assert!(error.message.contains(denied_model));
        }
        Expect::Internal(message) => assert_eq!(run.unwrap_err().to_string(), message),
    }
}

#[tokio::test]
async fn a_pending_object_read_keeps_the_write_waiting() {
    let scenario = with_failure(
        world(create("my-router", SIMPLE, None)),
        FailureInput::Pending,
    );
    let elapsed = Box::pin(timeout(PAUSE, run_scenario(&scenario)))
        .await
        .unwrap_err();
    assert!(elapsed.to_string().starts_with("deadline"));
}
