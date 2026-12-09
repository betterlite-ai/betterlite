#![cfg(test)]

use std::time::Duration;

use rstest::rstest;
use tokio::time::timeout;

use crate::member_router_writes::fixtures::scenario::input::Scenario;
use crate::member_router_writes::fixtures::scenario::outcome::Outcome;
use crate::member_router_writes::fixtures::scenario::run::run_scenario;

use super::support::{
    Expect, create, granted, obj, stored, stored_public, update, with_alias, with_caller,
    with_catalog, with_membership, with_organization, with_project, with_team, world,
};

const PAUSE: Duration = Duration::from_secs(2);

#[rstest]
#[case::create_with_configured_tiers(
    world(create(
        "my-router",
        r#"{"tiers": {"SIMPLE": "gpt-4o-mini", "MEDIUM": ["router-target", "gpt-4o-mini"]}}"#,
        Some("gpt-4o-mini"),
    )),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"MEDIUM":["router-target","gpt-4o-mini"],"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_without_tiers_uses_the_default_ladder(
    with_catalog(
        with_team(
            world(create("my-router", "{}", Some("gpt-4o-mini"))),
            &["gpt-4o-mini", "gpt-4o", "claude-sonnet-4-20250514"],
            &["user-1"],
        ),
        &[
            ("gpt-4o-mini", "openai/gpt-4o-mini"),
            ("gpt-4o", "openai/gpt-4o"),
            ("claude-sonnet-4-20250514", "openai/claude-sonnet-4-20250514"),
        ],
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"COMPLEX":["claude-sonnet-4-20250514"],"MEDIUM":["gpt-4o"],"REASONING":["claude-sonnet-4-20250514"],"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_without_a_default_model(
    world(create("my-router", r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#, None)),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_for_a_caller_without_a_team(
    with_caller(
        world(create("my-router", r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#, None)),
        r#"{"user_id":"user-1","user_role":"internal_user"}"#,
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_for_a_dashboard_caller(
    with_caller(
        world(create("my-router", r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#, None)),
        r#"{"user_id":"user-1","user_role":"internal_user","team_id":"litellm-dashboard"}"#,
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_for_an_org_admin(
    with_caller(
        world(create("my-router", r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#, None)),
        r#"{"user_id":"user-1","user_role":"org_admin","team_id":"team-1"}"#,
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_with_a_member_budget_that_allows_everything(
    with_membership(
        world(create("my-router", r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#, None)),
        &[],
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_with_an_organization_and_a_project(
    with_project(
        with_organization(
            world(create("my-router", r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#, None)),
            &["gpt-4o-mini"],
        ),
        Some("team-1"),
        false,
        &["gpt-4o-mini"],
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_with_an_llm_classifier(
    with_catalog(
        with_team(
            world(create(
                "my-router",
                r#"{"classifier_type": "llm", "classifier_llm_config": {"model": "classifier-model"}, "tiers": {"SIMPLE": "gpt-4o-mini"}}"#,
                None,
            )),
            &["gpt-4o-mini", "router-target", "classifier-model"],
            &["user-1"],
        ),
        &[
            ("gpt-4o-mini", "openai/gpt-4o-mini"),
            ("router-target", "openai/router-target"),
            ("classifier-model", "openai/classifier-model"),
        ],
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"llm","semantic_keyword_matching":false}"#),
)]
#[case::create_with_a_jev_classifier(
    with_team(
        world(create(
            "my-router",
            r#"{"classifier_type": "jev", "jev_classifier_config": {}, "tiers": {"SIMPLE": "gpt-4o-mini"}}"#,
            None,
        )),
        &["gpt-4o-mini", "router-target", "typesafe/jev-latest"],
        &["user-1"],
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"jev","semantic_keyword_matching":false}"#),
)]
#[case::create_with_a_jev_deployment(
    with_catalog(
        with_team(
            world(create(
                "my-router",
                r#"{"classifier_type": "jev", "jev_classifier_config": {"deployment_name": "jev-deployment"}, "tiers": {"SIMPLE": "gpt-4o-mini"}}"#,
                None,
            )),
            &["gpt-4o-mini", "router-target", "jev-deployment"],
            &["user-1"],
        ),
        &[
            ("gpt-4o-mini", "openai/gpt-4o-mini"),
            ("router-target", "openai/router-target"),
            ("jev-deployment", "openai/jev-deployment"),
        ],
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"jev","semantic_keyword_matching":false}"#),
)]
#[case::create_with_semantic_keyword_matching(
    with_catalog(
        with_team(
            world(create(
                "my-router",
                r#"{"semantic_keyword_matching": true, "embedding_model": "embed-model", "keyword_tier_rules": [{"keywords": ["fast"], "tier": "SIMPLE"}], "tiers": {"SIMPLE": "gpt-4o-mini"}}"#,
                None,
            )),
            &["gpt-4o-mini", "router-target", "embed-model"],
            &["user-1"],
        ),
        &[
            ("gpt-4o-mini", "openai/gpt-4o-mini"),
            ("router-target", "openai/router-target"),
            ("embed-model", "openai/embed-model"),
        ],
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":true}"#),
)]
#[case::create_with_context_compaction(
    with_catalog(
        with_team(
            world(create(
                "my-router",
                r#"{"context_compaction": {"model": "compactor-model"}, "tiers": {"SIMPLE": "gpt-4o-mini"}}"#,
                None,
            )),
            &["gpt-4o-mini", "router-target", "compactor-model"],
            &["user-1"],
        ),
        &[
            ("gpt-4o-mini", "openai/gpt-4o-mini"),
            ("router-target", "openai/router-target"),
            ("compactor-model", "openai/compactor-model"),
        ],
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_merges_tier_model_configs(
    world(create(
        "my-router",
        r#"{"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 3.0}}}, "tier_model_configs": {"SIMPLE": [{"model_name": "gpt-4o-mini", "litellm_params": {"temperature": 0.5}}]}}"#,
        None,
    )),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::create_with_a_team_alias(
    with_alias(
        with_team(
            world(create("my-router", r#"{"tiers": {"SIMPLE": "gpt-4o-mini"}}"#, None)),
            &["router-target"],
            &["user-1"],
        ),
        "gpt-4o-mini",
        "router-target",
    ),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":null,"actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_keeps_the_stored_configuration(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    granted(r#"{"team_id":"team-1","model_id":"router-1","public_name":"my-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_patch_overrides_the_default_model(
    world(update(
        obj(r#"{"litellm_params": {"complexity_router_default_model": "router-target"}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    granted(r#"{"team_id":"team-1","model_id":"router-1","public_name":"my-router","default_model":"router-target","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_reads_the_public_name_from_the_stored_info(
    world(update(
        obj(r#"{"model_name": "friendly-router", "litellm_params": {}}"#),
        stored_public("friendly-router"),
    )),
    granted(r#"{"team_id":"team-1","model_id":"router-1","public_name":"friendly-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_accepts_the_stored_model_name(
    world(update(
        obj(r#"{"model_name": "my-router", "litellm_params": {}}"#),
        stored_public("friendly-router"),
    )),
    granted(r#"{"team_id":"team-1","model_id":"router-1","public_name":"friendly-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_patch_replaces_the_configuration(
    world(update(
        obj(r#"{"litellm_params": {"complexity_router_config": {"tiers": {"SIMPLE": "gpt-4o-mini"}}}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    granted(r#"{"team_id":"team-1","model_id":"router-1","public_name":"my-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_with_a_numeric_model_id(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        stored(r#"{"id": 42, "team_id": "team-1"}"#),
    )),
    granted(r#"{"team_id":"team-1","model_id":"42","public_name":"my-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_with_a_negative_model_id(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        stored(r#"{"id": -7, "team_id": "team-1"}"#),
    )),
    granted(r#"{"team_id":"team-1","model_id":"-7","public_name":"my-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_with_a_decimal_model_id(
    world(update(
        obj(r#"{"litellm_params": {}}"#),
        stored(r#"{"id": 1.5, "team_id": "team-1"}"#),
    )),
    granted(r#"{"team_id":"team-1","model_id":null,"public_name":"my-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[case::update_with_matching_model_info(
    world(update(
        obj(r#"{"litellm_params": {}, "model_info": {"id": "router-1", "team_id": "team-1"}}"#),
        stored(r#"{"id":"router-1","team_id":"team-1"}"#),
    )),
    granted(r#"{"team_id":"team-1","model_id":"router-1","public_name":"my-router","default_model":"gpt-4o-mini","actor_user_id":"user-1","tiers":{"SIMPLE":["gpt-4o-mini"]},"classifier_type":"heuristic","semantic_keyword_matching":false}"#),
)]
#[tokio::test]
async fn member_router_writes_scenarios(#[case] scenario: Scenario, #[case] expected: Expect) {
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
