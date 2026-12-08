#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::member_router_writes::fixtures::scenario::input::{
    FailureInput, MembershipInput, ModelInput, OrganizationInput, ProjectInput, Scenario,
    TeamInput, WriteInput,
};
use betterlite_server_management::member_router_writes::fixtures::scenario::outcome::{
    ErrorView, GrantView, Outcome,
};
use betterlite_server_management::member_router_writes::fixtures::scenario::run::run_scenario;
use rstest::rstest;
use serde::Serialize;
use serde_json::json;

mod boundaries;

const MANAGE: &str = "/auto_router/manage";

fn object<T: Serialize>(value: T) -> JsonObject {
    serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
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

fn world(write: WriteInput) -> Scenario {
    Scenario {
        caller: object(
            json!({"user_id": "user-1", "user_role": "internal_user", "team_id": "team-1"}),
        ),
        team: team_input(&["gpt-4o-mini", "router-target"], &["user-1"]),
        membership: None,
        organization: None,
        project: None,
        catalog: vec![model("gpt-4o-mini"), model("router-target")],
        failure: FailureInput::None,
        objects: true,
        write,
    }
}

fn router_params<C: Serialize>(config: C, default_model: Option<&str>) -> JsonObject {
    let mut params = object(json!({
        "model": "auto_router/complexity_router",
        "complexity_router_config": config,
    }));
    if let Some(default) = default_model {
        params.insert(
            "complexity_router_default_model".to_owned(),
            Json::Text(default.to_owned()),
        );
    }
    params
}

fn deployment_body<P: Serialize, I: Serialize>(name: &str, params: P, info: I) -> JsonObject {
    object(json!({"model_name": name, "litellm_params": params, "model_info": info}))
}

fn create_write<C: Serialize>(name: &str, config: C, default_model: Option<&str>) -> WriteInput {
    WriteInput::Create {
        deployment: deployment_body(
            name,
            router_params(config, default_model),
            json!({"team_id": "team-1"}),
        ),
    }
}

fn simple_tier<P: Serialize>(params: P) -> JsonObject {
    object(json!({"tiers": {"SIMPLE": {"model_name": "gpt-4o-mini", "litellm_params": params}}}))
}

fn stored_router() -> JsonObject {
    stored_router_with_model("auto_router/complexity_router")
}

fn stored_router_with_model(model: &str) -> JsonObject {
    let mut params = router_params(
        json!({"tiers": {"SIMPLE": "gpt-4o-mini"}}),
        Some("gpt-4o-mini"),
    );
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    let mut row = deployment_body(
        "my-router",
        params,
        json!({"id": "router-1", "team_id": "team-1"}),
    );
    row.insert("created_by".to_owned(), Json::Text("user-1".to_owned()));
    row
}

fn with_owner(mut row: JsonObject, owner: &str) -> JsonObject {
    row.insert("created_by".to_owned(), Json::Text(owner.to_owned()));
    row
}

fn with_public_name(mut row: JsonObject, public_name: &str) -> JsonObject {
    let mut info = object(json!({"id": "router-1", "team_id": "team-1"}));
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text(public_name.to_owned()),
    );
    row.insert("model_info".to_owned(), Json::Object(info));
    row
}

fn with_info<I: Serialize>(mut row: JsonObject, info: I) -> JsonObject {
    row.insert("model_info".to_owned(), Json::Object(object(info)));
    row
}

fn with_params<I: Serialize>(mut row: JsonObject, params: I) -> JsonObject {
    row.insert("litellm_params".to_owned(), Json::Object(object(params)));
    row
}

fn with_updated_at(mut row: JsonObject, stamp: &str) -> JsonObject {
    row.insert("updated_at".to_owned(), Json::Text(stamp.to_owned()));
    row
}

fn update_write<P: Serialize, E: Serialize>(patch: P, existing: E) -> WriteInput {
    WriteInput::Update {
        patch: object(patch),
        existing: object(existing),
    }
}

fn update_patch<P: Serialize>(patch: P) -> WriteInput {
    update_write(patch, stored_router())
}

fn view(public_name: &str, tiers: &[(&str, Vec<&str>)]) -> GrantView {
    GrantView {
        team_id: "team-1".to_owned(),
        model_id: None,
        public_name: public_name.to_owned(),
        default_model: None,
        actor_user_id: Some("user-1".to_owned()),
        tiers: tiers
            .iter()
            .map(|(tier, models)| ((*tier).to_owned(), names(models)))
            .collect(),
        classifier_type: "heuristic".to_owned(),
        semantic_keyword_matching: false,
    }
}

enum Expect {
    Grant(Box<GrantView>),
    Refusal(u16, &'static str),
    Denial(u16, &'static str, &'static str),
    Internal(&'static str),
    Cancelled,
}

fn created(default_model: Option<&str>, tiers: &[(&str, Vec<&str>)]) -> Expect {
    let mut grant = view("my-router", tiers);
    grant.default_model = default_model.map(str::to_owned);
    Expect::Grant(Box::new(grant))
}

fn updated(public_name: &str) -> Expect {
    let mut grant = view(public_name, &[("SIMPLE", vec!["gpt-4o-mini"])]);
    grant.model_id = Some("router-1".to_owned());
    grant.default_model = Some("gpt-4o-mini".to_owned());
    Expect::Grant(Box::new(grant))
}

fn refusal(status: u16, message: &'static str) -> Expect {
    Expect::Refusal(status, message)
}

fn denial(error_type: &'static str, model: &'static str) -> Expect {
    Expect::Denial(403, error_type, model)
}

fn assert_grant(outcome: Outcome, expected: &GrantView) {
    match outcome {
        Outcome::Ok { grant } => assert_eq!(&grant, expected),
        Outcome::Failed { error } => panic!("expected a grant, got {error:?}"),
    }
}

// a refused scenario's error view, whichever refusal the case expected
fn failure(outcome: Outcome) -> ErrorView {
    match outcome {
        Outcome::Failed { error } => error,
        Outcome::Ok { grant } => panic!("expected a refusal, got {grant:?}"),
    }
}

fn assert_refusal(outcome: Outcome, status: u16, message: &str) {
    assert_eq!(
        failure(outcome),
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
    let error = failure(outcome);
    assert_eq!(error.status, status);
    assert_eq!(error.error_type.as_deref(), Some(error_type));
    assert_eq!(error.param.as_deref(), Some("model"));
    assert_eq!(error.code.as_deref(), Some("403"));
    assert!(error.message.contains(model));
}

// the successful and fallback paths: created routers, the default ladder, the stored config on a patch
#[rstest]
#[case::create_with_configured_tiers(
    world(create_write(
        "my-router",
        json!({"tiers": {"SIMPLE": "gpt-4o-mini", "MEDIUM": ["router-target", "gpt-4o-mini"]}}),
        Some("gpt-4o-mini"),
    )),
    created(
        Some("gpt-4o-mini"),
        &[("SIMPLE", vec!["gpt-4o-mini"]), ("MEDIUM", vec!["router-target", "gpt-4o-mini"])],
    ),
)]
#[case::create_without_tiers_uses_the_default_ladder(
    {
        let mut scenario = world(create_write("my-router", json!({}), Some("gpt-4o-mini")));
        scenario.team = team_input(
            &["gpt-4o-mini", "gpt-4o", "claude-sonnet-4-20250514"],
            &["user-1"],
        );
        scenario.catalog = vec![
            model("gpt-4o-mini"),
            model("gpt-4o"),
            model("claude-sonnet-4-20250514"),
        ];
        scenario
    },
    created(
        Some("gpt-4o-mini"),
        &[
            ("SIMPLE", vec!["gpt-4o-mini"]),
            ("MEDIUM", vec!["gpt-4o"]),
            ("COMPLEX", vec!["claude-sonnet-4-20250514"]),
            ("REASONING", vec!["claude-sonnet-4-20250514"]),
        ],
    ),
)]
#[case::create_without_a_default_model(
    world(create_write("my-router", json!({"tiers": {"SIMPLE": "gpt-4o-mini"}}), None)),
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_for_a_caller_without_a_team(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({"tiers": {"SIMPLE": "gpt-4o-mini"}}),
            None,
        ));
        scenario.caller = object(json!({"user_id": "user-1", "user_role": "internal_user"}));
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_for_a_dashboard_caller(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({"tiers": {"SIMPLE": "gpt-4o-mini"}}),
            None,
        ));
        scenario.caller = object(json!({
            "user_id": "user-1",
            "user_role": "internal_user",
            "team_id": "litellm-dashboard",
        }));
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_for_an_org_admin(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({"tiers": {"SIMPLE": "gpt-4o-mini"}}),
            None,
        ));
        scenario.caller = object(json!({"user_id": "user-1", "user_role": "org_admin", "team_id": "team-1"}));
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_with_a_member_budget_that_allows_everything(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({"tiers": {"SIMPLE": "gpt-4o-mini"}}),
            None,
        ));
        scenario.membership = Some(MembershipInput {
            user_id: "user-1".to_owned(),
            team_id: "team-1".to_owned(),
            allowed: Some(Vec::new()),
        });
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_with_an_organization_and_a_project(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({"tiers": {"SIMPLE": "gpt-4o-mini"}}),
            None,
        ));
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario.organization = Some(OrganizationInput {
            organization_id: "org-1".to_owned(),
            models: names(&["gpt-4o-mini"]),
        });
        scenario.caller = object(json!({
            "user_id": "user-1",
            "user_role": "internal_user",
            "team_id": "team-1",
            "project_id": "project-1",
        }));
        scenario.project = Some(ProjectInput {
            project_id: "project-1".to_owned(),
            team_id: Some("team-1".to_owned()),
            blocked: false,
            models: names(&["gpt-4o-mini"]),
        });
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_with_an_llm_classifier(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({
                "classifier_type": "llm",
                "classifier_llm_config": {"model": "classifier-model"},
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }),
            None,
        ));
        scenario.team = team_input(
            &["gpt-4o-mini", "router-target", "classifier-model"],
            &["user-1"],
        );
        scenario.catalog.push(model("classifier-model"));
        scenario
    },
    {
        let mut grant = view("my-router", &[("SIMPLE", vec!["gpt-4o-mini"])]);
        grant.classifier_type = "llm".to_owned();
        Expect::Grant(Box::new(grant))
    },
)]
#[case::create_with_a_jev_classifier(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({
                "classifier_type": "jev",
                "jev_classifier_config": {},
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }),
            None,
        ));
        scenario.team = team_input(
            &["gpt-4o-mini", "router-target", "typesafe/jev-latest"],
            &["user-1"],
        );
        scenario
    },
    {
        let mut grant = view("my-router", &[("SIMPLE", vec!["gpt-4o-mini"])]);
        grant.classifier_type = "jev".to_owned();
        Expect::Grant(Box::new(grant))
    },
)]
#[case::create_with_a_jev_deployment(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({
                "classifier_type": "jev",
                "jev_classifier_config": {"deployment_name": "jev-deployment"},
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }),
            None,
        ));
        scenario.team = team_input(
            &["gpt-4o-mini", "router-target", "jev-deployment"],
            &["user-1"],
        );
        scenario.catalog.push(model("jev-deployment"));
        scenario
    },
    {
        let mut grant = view("my-router", &[("SIMPLE", vec!["gpt-4o-mini"])]);
        grant.classifier_type = "jev".to_owned();
        Expect::Grant(Box::new(grant))
    },
)]
#[case::create_with_semantic_keyword_matching(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({
                "semantic_keyword_matching": true,
                "embedding_model": "embed-model",
                "keyword_tier_rules": [{"keywords": ["fast"], "tier": "SIMPLE"}],
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }),
            None,
        ));
        scenario.team = team_input(&["gpt-4o-mini", "router-target", "embed-model"], &["user-1"]);
        scenario.catalog.push(model("embed-model"));
        scenario
    },
    {
        let mut grant = view("my-router", &[("SIMPLE", vec!["gpt-4o-mini"])]);
        grant.semantic_keyword_matching = true;
        Expect::Grant(Box::new(grant))
    },
)]
#[case::create_with_context_compaction(
    {
        let mut scenario = world(create_write(
            "my-router",
            json!({
                "context_compaction": {"model": "compactor-model"},
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }),
            None,
        ));
        scenario.team = team_input(&["gpt-4o-mini", "router-target", "compactor-model"], &["user-1"]);
        scenario.catalog.push(model("compactor-model"));
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::update_keeps_the_stored_configuration(
    world(update_patch(json!({"litellm_params": {}}))),
    updated("my-router"),
)]
#[case::update_patch_overrides_the_default_model(
    world(update_patch(json!({"litellm_params": {"complexity_router_default_model": "router-target"}}))),
    {
        let mut grant = view("my-router", &[("SIMPLE", vec!["gpt-4o-mini"])]);
        grant.model_id = Some("router-1".to_owned());
        grant.default_model = Some("router-target".to_owned());
        Expect::Grant(Box::new(grant))
    },
)]
#[case::update_reads_the_public_name_from_the_stored_info(
    {
        let row = with_public_name(stored_router(), "friendly-router");
        world(update_write(
            json!({"model_name": "friendly-router", "litellm_params": {}}),
            row,
        ))
    },
    updated("friendly-router"),
)]
#[case::update_accepts_the_stored_model_name(
    {
        let row = with_public_name(stored_router(), "friendly-router");
        world(update_write(
            json!({"model_name": "my-router", "litellm_params": {}}),
            row,
        ))
    },
    updated("friendly-router"),
)]
#[tokio::test]
async fn member_router_writes_behaviors(#[case] scenario: Scenario, #[case] expected: Expect) {
    let outcome = Box::pin(run_scenario(&scenario)).await.unwrap();
    match expected {
        Expect::Grant(grant) => assert_grant(outcome, &grant),
        Expect::Refusal(status, message) => assert_refusal(outcome, status, message),
        Expect::Denial(status, error_type, model) => {
            assert_denial(outcome, status, error_type, model)
        }
        Expect::Internal(message) => {
            panic!("the behavior table expects no read failure: {message}")
        }
        Expect::Cancelled => panic!("the behavior table expects no cancellation"),
    }
}
