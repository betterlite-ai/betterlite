use std::time::Duration;

use betterlite_models::decisions::Json;
use betterlite_server_management::member_router_writes::fixtures::scenario::input::{
    FailureInput, MembershipInput, ModelInput, OrganizationInput, ProjectInput, Scenario,
    WriteInput,
};
use betterlite_server_management::member_router_writes::fixtures::scenario::run::run_scenario;
use rstest::rstest;
use tokio::time::timeout;

use super::{
    Expect, SIMPLE_TIERS, TEAM_INFO, assert_denial, assert_grant, assert_refusal, create_write,
    created, denial, deployment_body, model, names, obj, refusal, router_params, simple_tier,
    stored_router, stored_router_with_model, team_input, update_patch, update_write, updated,
    with_info, with_owner, with_params, with_public_name, with_updated_at, world,
};

const PAUSE: Duration = Duration::from_millis(50);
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
const JEVA_KEY: &str = "Invalid member auto-router configuration at jev_classifier_config.api_key.";
const CONFIG_ROOT: &str = "Invalid member auto-router configuration at .";
const PROJECT_CALLER: &str = r#"{"user_id": "user-1", "user_role": "internal_user", "team_id": "team-1", "project_id": "project-1"}"#;

// refusals, field bounds, read failures and the cancellation of a pending membership read
#[rstest]
#[case::role_outside_the_team_roles(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(r#"{"user_id": "user-1", "user_role": "proxy_admin", "team_id": "team-1"}"#);
        scenario
    },
    refusal(403, TEAM_DENIED),
)]
#[case::missing_user_id(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(r#"{"user_role": "internal_user", "team_id": "team-1"}"#);
        scenario
    },
    refusal(403, TEAM_DENIED),
)]
#[case::caller_from_another_team(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(r#"{"user_id": "user-1", "user_role": "internal_user", "team_id": "team-2"}"#);
        scenario
    },
    refusal(403, TEAM_DENIED),
)]
#[case::caller_is_not_a_member(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.team = team_input(&["gpt-4o-mini", "router-target"], &[]);
        scenario
    },
    refusal(403, TEAM_DENIED),
)]
#[case::team_without_the_manage_permission(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.team.permissions = Some(Vec::new());
        scenario
    },
    refusal(403, TEAM_DENIED),
)]
#[case::team_with_no_permissions(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.team.permissions = None;
        scenario
    },
    refusal(403, TEAM_DENIED),
)]
#[case::blocked_team(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.team.blocked = true;
        scenario
    },
    refusal(403, TEAM_DENIED),
)]
#[case::empty_router_name(
    world(create_write("", obj(SIMPLE_TIERS), None)),
    refusal(400, BAD_NAME)
)]
#[case::router_name_with_spaces(
    world(create_write(" my-router", obj(SIMPLE_TIERS), None)),
    refusal(400, BAD_NAME)
)]
#[case::router_name_with_a_wildcard(
    world(create_write("my*router", obj(SIMPLE_TIERS), None)),
    refusal(400, BAD_NAME)
)]
#[case::router_name_with_the_internal_prefix(
    world(create_write("model_name_x", obj(SIMPLE_TIERS), None)),
    refusal(400, BAD_NAME)
)]
#[case::create_with_an_extra_top_field(
    {
        let mut deployment = deployment_body(
            "my-router",
            router_params(obj(SIMPLE_TIERS), None),
            obj(TEAM_INFO),
        );
        deployment.insert("blocked".to_owned(), Json::Bool(false));
        world(WriteInput::Create { deployment })
    },
    refusal(403, RESTRICTED),
)]
#[case::create_with_an_extra_param(
    {
        let mut params = router_params(obj(SIMPLE_TIERS), None);
        params.insert(
            "api_base".to_owned(),
            Json::Text("https://example.invalid".to_owned()),
        );
        world(WriteInput::Create {
            deployment: deployment_body("my-router", params, obj(TEAM_INFO)),
        })
    },
    refusal(403, RESTRICTED),
)]
#[case::create_without_litellm_params(
    world(WriteInput::Create {
        deployment: obj(r#"{"model_name": "my-router"}"#),
    }),
    refusal(403, RESTRICTED),
)]
#[case::create_without_a_model(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": "my-router",
            "litellm_params": {"complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}},
            "model_info": {"team_id": "team-1"},
        }"#),
    }),
    refusal(400, MODEL_FIELD),
)]
#[case::create_with_a_numeric_model(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": "my-router",
            "litellm_params": {"model": 7, "complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}},
            "model_info": {"team_id": "team-1"},
        }"#),
    }),
    refusal(400, MODEL_FIELD),
)]
#[case::create_with_a_numeric_name(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": 7,
            "litellm_params": {"model": "auto_router/complexity_router", "complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}},
            "model_info": {"team_id": "team-1"},
        }"#),
    }),
    refusal(400, NAME_FIELD),
)]
#[case::create_with_a_text_model_info(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": "my-router",
            "litellm_params": {"model": "auto_router/complexity_router", "complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}},
            "model_info": "x",
        }"#),
    }),
    refusal(400, INFO_FIELD),
)]
#[case::create_with_a_numeric_info_team(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": "my-router",
            "litellm_params": {"model": "auto_router/complexity_router", "complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}},
            "model_info": {"team_id": 7},
        }"#),
    }),
    refusal(400, INFO_TEAM_FIELD),
)]
#[case::create_with_a_boolean_info_id(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": "my-router",
            "litellm_params": {"model": "auto_router/complexity_router", "complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}},
            "model_info": {"id": true},
        }"#),
    }),
    refusal(400, INFO_ID_FIELD),
)]
#[case::create_with_a_numeric_default_model(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": "my-router",
            "litellm_params": {"model": "auto_router/complexity_router", "complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}, "complexity_router_default_model": 7},
            "model_info": {"team_id": "team-1"},
        }"#),
    }),
    refusal(400, DEFAULT_MODEL_FIELD),
)]
#[case::create_with_an_unconfigured_default_model(
    world(create_write("my-router", obj(SIMPLE_TIERS), Some("missing-default"))),
    refusal(400, MISSING_DEFAULT)
)]
#[case::create_with_a_target_the_key_cannot_call(
    {
        let mut scenario = world(create_write(
            "my-router",
            obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#),
            None,
        ));
        scenario.caller = obj(r#"{"user_id": "user-1", "user_role": "internal_user", "team_id": "team-1", "models": ["gpt-4o-mini"]}"#);
        scenario
    },
    denial("key_model_access_denied", "router-target"),
)]
#[case::create_with_a_model_that_is_not_a_complexity_router(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": "my-router",
            "litellm_params": {"model": "gpt-4o"},
            "model_info": {"team_id": "team-1"},
        }"#),
    }),
    refusal(403, NOT_COMPLEXITY),
)]
#[case::create_without_a_config(
    world(WriteInput::Create {
        deployment: obj(r#"{
            "model_name": "my-router",
            "litellm_params": {"model": "auto_router/complexity_router"},
            "model_info": {"team_id": "team-1"},
        }"#),
    }),
    refusal(400, CONFIG_REQUIRED),
)]
#[case::create_with_an_unknown_config_key(
    world(create_write(
        "my-router",
        obj(r#"{"mystery": 1, "tiers": {"SIMPLE": "gpt-4o-mini"}}"#),
        None,
    )),
    refusal(400, "Invalid member auto-router configuration at mystery.")
)]
#[case::create_with_plugins(
    world(create_write(
        "my-router",
        obj(r#"{"plugins": [], "tiers": {"SIMPLE": "gpt-4o-mini"}}"#),
        None,
    )),
    refusal(400, "Invalid member auto-router configuration at plugins.")
)]
#[case::create_with_temperature_above_two(
    world(create_write("my-router", simple_tier(obj(r#"{"temperature": 2.0001}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at temperature.")
)]
#[case::create_with_temperature_at_the_limit(
    world(create_write(
        "my-router",
        simple_tier(obj(r#"{"temperature": 2.0}"#)),
        None,
    )),
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_with_top_p_above_one(
    world(create_write("my-router", simple_tier(obj(r#"{"top_p": 1.0001}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at top_p.")
)]
#[case::create_with_top_p_at_the_limit(
    world(create_write(
        "my-router",
        simple_tier(obj(r#"{"top_p": 1.0}"#)),
        None,
    )),
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_with_a_penalty_above_two(
    world(create_write(
        "my-router",
        simple_tier(obj(r#"{"frequency_penalty": 2.0001}"#)),
        None,
    )),
    refusal(400, "Invalid member auto-router configuration at frequency_penalty.")
)]
#[case::create_with_a_penalty_at_the_negative_limit(
    world(create_write(
        "my-router",
        simple_tier(obj(r#"{"presence_penalty": -2.0}"#)),
        None,
    )),
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_with_max_tokens_at_the_limit(
    world(create_write(
        "my-router",
        simple_tier(obj(r#"{"max_tokens": 1000000}"#)),
        None,
    )),
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_with_max_tokens_above_the_limit(
    world(create_write("my-router", simple_tier(obj(r#"{"max_tokens": 1000001}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at max_tokens.")
)]
#[case::create_with_a_zero_max_tokens(
    world(create_write("my-router", simple_tier(obj(r#"{"max_tokens": 0}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at max_tokens.")
)]
#[case::create_with_a_fractional_seed(
    world(create_write("my-router", simple_tier(obj(r#"{"seed": 1.5}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at seed.")
)]
#[case::create_with_an_unknown_generation_param(
    world(create_write("my-router", simple_tier(obj(r#"{"best_of": 2}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at best_of.")
)]
#[case::create_with_a_bad_thinking_kind(
    world(create_write("my-router", simple_tier(obj(r#"{"thinking": {"type": "on"}}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at thinking.type.")
)]
#[case::create_with_thinking_without_a_type(
    world(create_write("my-router", simple_tier(obj(r#"{"thinking": {}}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at thinking.type.")
)]
#[case::create_with_a_zero_thinking_budget(
    world(create_write(
        "my-router",
        simple_tier(obj(r#"{"thinking": {"type": "enabled", "budget_tokens": 0}}"#)),
        None,
    )),
    refusal(
        400,
        "Invalid member auto-router configuration at thinking.budget_tokens."
    )
)]
#[case::create_with_a_verbosity_outside_the_set(
    world(create_write("my-router", simple_tier(obj(r#"{"verbosity": "loud"}"#)), None,)),
    refusal(400, "Invalid member auto-router configuration at verbosity.")
)]
#[case::create_with_a_jev_api_key(
    world(create_write(
        "my-router",
        obj(
            r#"{
            "classifier_type": "jev",
            "jev_classifier_config": {"api_key": "sk-secret"},
            "tiers": {"SIMPLE": "gpt-4o-mini"},
        }"#
        ),
        None,
    )),
    refusal(400, JEVA_KEY)
)]
#[case::create_with_a_jev_api_base_without_a_key(
    world(create_write(
        "my-router",
        obj(
            r#"{
            "classifier_type": "jev",
            "jev_classifier_config": {"api_base": "https://example.invalid"},
            "tiers": {"SIMPLE": "gpt-4o-mini"},
        }"#
        ),
        None,
    )),
    refusal(400, CONFIG_ROOT)
)]
#[case::create_with_jev_credentials_and_a_deployment(
    world(create_write(
        "my-router",
        obj(
            r#"{
            "classifier_type": "jev",
            "jev_classifier_config": {"deployment_name": "judge", "api_key": "sk-secret"},
            "tiers": {"SIMPLE": "gpt-4o-mini"},
        }"#
        ),
        None,
    )),
    refusal(400, CONFIG_ROOT)
)]
#[case::create_with_a_blank_jev_deployment(
    world(create_write(
        "my-router",
        obj(
            r#"{
            "classifier_type": "jev",
            "jev_classifier_config": {"deployment_name": " "},
            "tiers": {"SIMPLE": "gpt-4o-mini"},
        }"#
        ),
        None,
    )),
    refusal(400, CONFIG_ROOT)
)]
#[case::create_with_a_jev_classifier_without_its_config(
    world(create_write(
        "my-router",
        obj(r#"{"classifier_type": "jev", "tiers": {"SIMPLE": "gpt-4o-mini"}}"#),
        None,
    )),
    refusal(400, CONFIG_ROOT)
)]
#[case::create_with_a_jev_config_but_no_jev_classifier(
    world(create_write(
        "my-router",
        obj(r#"{"jev_classifier_config": {}, "tiers": {"SIMPLE": "gpt-4o-mini"}}"#),
        None,
    )),
    refusal(400, CONFIG_ROOT)
)]
#[case::create_with_an_llm_classifier_without_config(
    world(create_write(
        "my-router",
        obj(r#"{"classifier_type": "llm", "tiers": {"SIMPLE": "gpt-4o-mini"}}"#),
        None,
    )),
    refusal(400, CONFIG_ROOT)
)]
#[case::create_with_the_custom_classifier(
    world(create_write(
        "my-router",
        obj(r#"{"classifier_type": "custom", "tiers": {"SIMPLE": "gpt-4o-mini"}}"#),
        None,
    )),
    refusal(400, CONFIG_ROOT)
)]
#[case::create_with_semantic_keyword_matching_without_an_embedding_model(
    world(create_write(
        "my-router",
        obj(
            r#"{
            "semantic_keyword_matching": true,
            "keyword_tier_rules": [{"keywords": ["fast"], "tier": "SIMPLE"}],
            "tiers": {"SIMPLE": "gpt-4o-mini"},
        }"#
        ),
        None,
    )),
    refusal(400, CONFIG_ROOT)
)]
#[case::create_with_a_non_boolean_semantic_flag(
    world(create_write(
        "my-router",
        obj(r#"{"semantic_keyword_matching": "yes", "tiers": {"SIMPLE": "gpt-4o-mini"}}"#),
        None,
    )),
    refusal(
        400,
        "Invalid member auto-router configuration at semantic_keyword_matching."
    )
)]
#[case::create_with_a_tier_number(
    world(create_write("my-router", obj(r#"{"tiers": {"SIMPLE": 1}}"#), None,)),
    refusal(400, "Invalid member auto-router configuration at tiers.")
)]
#[case::create_with_duplicate_tier_models(
    world(create_write(
        "my-router",
        obj(r#"{"tiers": {"SIMPLE": ["gpt-4o-mini", "gpt-4o-mini"]}}"#),
        None,
    )),
    refusal(400, "Invalid member auto-router configuration at tiers.")
)]
#[case::create_with_an_unconfigured_target(
    world(create_write(
        "my-router",
        obj(r#"{"tiers": {"SIMPLE": "missing-model"}}"#),
        Some("gpt-4o-mini"),
    )),
    refusal(400, MISSING_TARGET)
)]
#[case::create_with_a_strategy_router_target(
    {
        let mut scenario = world(create_write(
            "my-router",
            obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#),
            None,
        ));
        scenario.catalog = vec![
            model("gpt-4o-mini"),
            ModelInput {
                model_name: "router-target".to_owned(),
                model: "auto_router/quality_router".to_owned(),
            },
        ];
        scenario
    },
    refusal(400, STRATEGY_TARGET),
)]
#[case::create_with_a_tier_the_team_cannot_reach(
    {
        let mut scenario = world(create_write(
            "my-router",
            obj(r#"{"tiers": {"SIMPLE": "unlisted-model"}}"#),
            None,
        ));
        scenario.catalog.push(model("unlisted-model"));
        scenario
    },
    denial("team_model_access_denied", "unlisted-model"),
)]
#[case::create_with_a_tier_the_member_budget_denies(
    {
        let mut scenario = world(create_write(
            "my-router",
            obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#),
            None,
        ));
        scenario.membership = Some(MembershipInput {
            user_id: "user-1".to_owned(),
            team_id: "team-1".to_owned(),
            allowed: Some(names(&["gpt-4o-mini"])),
        });
        scenario
    },
    denial("team_model_access_denied", "router-target"),
)]
#[case::create_with_a_tier_the_organization_denies(
    {
        let mut scenario = world(create_write(
            "my-router",
            obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#),
            None,
        ));
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario.organization = Some(OrganizationInput {
            organization_id: "org-1".to_owned(),
            models: names(&["gpt-4o-mini"]),
        });
        scenario
    },
    denial("org_model_access_denied", "router-target"),
)]
#[case::create_with_a_tier_the_project_denies(
    {
        let mut scenario = world(create_write(
            "my-router",
            obj(r#"{"tiers": {"SIMPLE": "router-target"}}"#),
            None,
        ));
        scenario.caller = obj(PROJECT_CALLER);
        scenario.project = Some(ProjectInput {
            project_id: "project-1".to_owned(),
            team_id: Some("team-1".to_owned()),
            blocked: false,
            models: names(&["gpt-4o-mini"]),
        });
        scenario
    },
    denial("project_model_access_denied", "router-target"),
)]
#[case::create_with_a_missing_organization(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario
    },
    refusal(403, ORGANIZATION_UNAVAILABLE),
)]
#[case::create_with_a_missing_project(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(PROJECT_CALLER);
        scenario
    },
    refusal(403, PROJECT_UNAVAILABLE),
)]
#[case::create_with_a_project_of_another_team(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(PROJECT_CALLER);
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
#[case::create_with_a_blocked_project(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(PROJECT_CALLER);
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
#[case::create_without_a_database(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.objects = false;
        scenario
    },
    refusal(503, NO_DATABASE),
)]
#[case::create_with_a_membership_read_failure(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.failure = FailureInput::Membership;
        scenario
    },
    Expect::Internal(MEMBERSHIP_READ),
)]
#[case::create_with_an_organization_read_failure(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario.failure = FailureInput::Organization;
        scenario
    },
    Expect::Internal(ORGANIZATION_READ),
)]
#[case::create_with_a_project_read_failure(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(PROJECT_CALLER);
        scenario.failure = FailureInput::Project;
        scenario
    },
    Expect::Internal(PROJECT_READ),
)]
#[case::create_whose_membership_read_hangs(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.failure = FailureInput::Pending;
        scenario
    },
    Expect::Cancelled,
)]
#[case::update_by_another_owner(
    world(update_write(
        obj(r#"{"litellm_params": {}}"#),
        with_owner(stored_router(), "user-2"),
    )),
    refusal(403, NOT_OWNER)
)]
#[case::update_with_a_foreign_team_info(
    world(update_patch(obj(
        r#"{
        "litellm_params": {},
        "model_info": {"team_id": "team-2"},
    }"#
    ))),
    refusal(403, OWNERSHIP)
)]
#[case::update_with_an_administrative_info_field(
    world(update_patch(obj(
        r#"{
        "litellm_params": {},
        "model_info": {"db_model": true},
    }"#
    ))),
    refusal(403, OWNERSHIP)
)]
#[case::update_with_another_model_id(
    world(update_patch(obj(
        r#"{
        "litellm_params": {},
        "model_info": {"id": "router-2"},
    }"#
    ))),
    refusal(403, OWNERSHIP)
)]
#[case::update_with_a_matching_model_id(
    world(update_patch(obj(
        r#"{
        "litellm_params": {},
        "model_info": {"id": "router-1", "team_id": "team-1"},
    }"#
    ))),
    updated("my-router")
)]
#[case::update_with_a_stored_empty_public_name(
    world(update_write(
        obj(r#"{"litellm_params": {}}"#),
        with_public_name(stored_router(), ""),
    )),
    refusal(400, BAD_NAME)
)]
#[case::update_with_a_patch_info_and_no_stored_id(
    world(update_write(
        obj(r#"{"litellm_params": {}, "model_info": {"team_id": "team-1"}}"#),
        with_info(stored_router(), obj(r#"{"team_id": "team-1"}"#)),
    )),
    refusal(403, OWNERSHIP)
)]
#[case::update_with_the_blocked_field(
    world(update_patch(obj(r#"{"litellm_params": {}, "blocked": true}"#))),
    refusal(403, RESTRICTED)
)]
#[case::update_with_a_restricted_param(
    world(update_patch(obj(r#"{"litellm_params": {"api_base": "https://example.invalid"}}"#),)),
    refusal(403, RESTRICTED)
)]
#[case::update_without_params(
    world(update_patch(obj(r#"{"model_name": "my-router"}"#))),
    refusal(403, RESTRICTED)
)]
#[case::update_with_a_numeric_model(
    world(update_patch(obj(r#"{"litellm_params": {"model": 7}}"#),)),
    refusal(400, MODEL_FIELD)
)]
#[case::update_with_a_numeric_name(
    world(update_patch(obj(r#"{"model_name": 7, "litellm_params": {}}"#),)),
    refusal(400, NAME_FIELD)
)]
#[case::update_with_a_text_model_info(
    world(update_patch(obj(r#"{"litellm_params": {}, "model_info": "x"}"#),)),
    refusal(400, INFO_FIELD)
)]
#[case::update_with_a_numeric_default_model(
    world(update_patch(obj(r#"{"litellm_params": {"complexity_router_default_model": 7}}"#),)),
    refusal(400, DEFAULT_MODEL_FIELD)
)]
#[case::update_to_another_model(
    world(update_patch(obj(r#"{"litellm_params": {"model": "auto_router/quality_router"}}"#),)),
    refusal(403, NOT_COMPLEXITY)
)]
#[case::update_of_a_stored_quality_router(
    world(update_write(
        obj(r#"{"litellm_params": {}}"#),
        stored_router_with_model("auto_router/quality_router"),
    )),
    refusal(403, NOT_COMPLEXITY)
)]
#[case::update_that_renames_the_router(
    world(update_patch(obj(r#"{"model_name": "other-router", "litellm_params": {}}"#),)),
    refusal(403, RENAME)
)]
#[case::update_without_a_stored_config(
    world(update_write(
        obj(r#"{"litellm_params": {}}"#),
        with_params(stored_router(), obj(r#"{"model": "auto_router/complexity_router"}"#),),
    )),
    refusal(400, CONFIG_REQUIRED)
)]
#[case::update_with_a_bad_stored_timestamp(
    world(update_write(
        obj(r#"{"litellm_params": {}}"#),
        with_updated_at(stored_router(), "not-a-timestamp"),
    )),
    Expect::Internal(ROW_READ)
)]
#[case::update_without_a_model_name(
    world(update_write(obj(r#"{"litellm_params": {}}"#), obj(r#"{"litellm_params": {}}"#),)),
    refusal(400, NAME_FIELD)
)]
#[case::update_with_a_config_patch(
    world(update_patch(obj(
        r#"{
            "litellm_params": {"complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}},
        }"#
    ),)),
    updated("my-router")
)]
#[case::update_with_an_invalid_config_patch(
    world(update_patch(obj(
        r#"{"litellm_params": {"complexity_router_config": {"mystery": 1}}}"#
    ),)),
    refusal(400, "Invalid member auto-router configuration at mystery.")
)]
#[tokio::test]
async fn member_router_writes_boundaries(#[case] scenario: Scenario, #[case] expected: Expect) {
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
        Expect::Grant(_) | Expect::Refusal(_, _) | Expect::Denial(_, _, _) => {}
    }
    let outcome = Box::pin(run_scenario(&scenario)).await.unwrap();
    match expected {
        Expect::Grant(grant) => assert_grant(outcome, &grant),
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
