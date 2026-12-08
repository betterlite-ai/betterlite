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

mod boundaries;

const MANAGE: &str = "/auto_router/manage";
const CALLER: &str = r#"{"user_id":"user-1","user_role":"internal_user","team_id":"team-1"}"#;
const TEAM_INFO: &str = r#"{"team_id":"team-1"}"#;
const STORED_INFO: &str = r#"{"id":"router-1","team_id":"team-1"}"#;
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

fn world(write: WriteInput) -> Scenario {
    Scenario {
        caller: obj(CALLER),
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

fn deployment_body(name: &str, params: JsonObject, info: JsonObject) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert("model_name".to_owned(), Json::Text(name.to_owned()));
    body.insert("litellm_params".to_owned(), Json::Object(params));
    body.insert("model_info".to_owned(), Json::Object(info));
    body
}

fn create_write(name: &str, config: JsonObject, default_model: Option<&str>) -> WriteInput {
    WriteInput::Create {
        deployment: deployment_body(name, router_params(config, default_model), obj(TEAM_INFO)),
    }
}

fn simple_tier(params: JsonObject) -> JsonObject {
    let mut tier = JsonObject::new();
    tier.insert(
        "model_name".to_owned(),
        Json::Text("gpt-4o-mini".to_owned()),
    );
    tier.insert("litellm_params".to_owned(), Json::Object(params));
    let mut tiers = JsonObject::new();
    tiers.insert("SIMPLE".to_owned(), Json::Object(tier));
    let mut config = JsonObject::new();
    config.insert("tiers".to_owned(), Json::Object(tiers));
    config
}

fn stored_router() -> JsonObject {
    stored_router_with_model("auto_router/complexity_router")
}

fn stored_router_with_model(model: &str) -> JsonObject {
    let mut params = router_params(obj(SIMPLE_TIERS), Some("gpt-4o-mini"));
    params.insert("model".to_owned(), Json::Text(model.to_owned()));
    let mut row = deployment_body("my-router", params, obj(STORED_INFO));
    row.insert("created_by".to_owned(), Json::Text("user-1".to_owned()));
    row
}

fn with_owner(mut row: JsonObject, owner: &str) -> JsonObject {
    row.insert("created_by".to_owned(), Json::Text(owner.to_owned()));
    row
}

fn with_public_name(mut row: JsonObject, public_name: &str) -> JsonObject {
    let mut info = obj(STORED_INFO);
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text(public_name.to_owned()),
    );
    row.insert("model_info".to_owned(), Json::Object(info));
    row
}

fn with_info(mut row: JsonObject, info: JsonObject) -> JsonObject {
    row.insert("model_info".to_owned(), Json::Object(info));
    row
}

fn with_params(mut row: JsonObject, params: JsonObject) -> JsonObject {
    row.insert("litellm_params".to_owned(), Json::Object(params));
    row
}

fn with_updated_at(mut row: JsonObject, stamp: &str) -> JsonObject {
    row.insert("updated_at".to_owned(), Json::Text(stamp.to_owned()));
    row
}

fn update_write(patch: JsonObject, existing: JsonObject) -> WriteInput {
    WriteInput::Update { patch, existing }
}

fn update_patch(patch: JsonObject) -> WriteInput {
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
        obj(r#"{"tiers": {"SIMPLE": "gpt-4o-mini", "MEDIUM": ["router-target", "gpt-4o-mini"]}}"#),
        Some("gpt-4o-mini"),
    )),
    created(
        Some("gpt-4o-mini"),
        &[("SIMPLE", vec!["gpt-4o-mini"]), ("MEDIUM", vec!["router-target", "gpt-4o-mini"])],
    ),
)]
#[case::create_without_tiers_uses_the_default_ladder(
    {
        let mut scenario = world(create_write("my-router", obj("{}"), Some("gpt-4o-mini")));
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
    world(create_write("my-router", obj(SIMPLE_TIERS), None)),
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_for_a_caller_without_a_team(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(r#"{"user_id": "user-1", "user_role": "internal_user"}"#);
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_for_a_dashboard_caller(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller = obj(
            r#"{"user_id": "user-1", "user_role": "internal_user", "team_id": "litellm-dashboard"}"#,
        );
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_for_an_org_admin(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.caller =
            obj(r#"{"user_id": "user-1", "user_role": "org_admin", "team_id": "team-1"}"#);
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::create_with_a_member_budget_that_allows_everything(
    {
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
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
        let mut scenario = world(create_write("my-router", obj(SIMPLE_TIERS), None));
        scenario.team.organization_id = Some("org-1".to_owned());
        scenario.organization = Some(OrganizationInput {
            organization_id: "org-1".to_owned(),
            models: names(&["gpt-4o-mini"]),
        });
        scenario.caller = obj(
            r#"{"user_id": "user-1", "user_role": "internal_user", "team_id": "team-1", "project_id": "project-1"}"#,
        );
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
            obj(r#"{
                "classifier_type": "llm",
                "classifier_llm_config": {"model": "classifier-model"},
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }"#),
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
            obj(r#"{
                "classifier_type": "jev",
                "jev_classifier_config": {},
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }"#),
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
            obj(r#"{
                "classifier_type": "jev",
                "jev_classifier_config": {"deployment_name": "jev-deployment"},
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }"#),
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
            obj(r#"{
                "semantic_keyword_matching": true,
                "embedding_model": "embed-model",
                "keyword_tier_rules": [{"keywords": ["fast"], "tier": "SIMPLE"}],
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }"#),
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
            obj(r#"{
                "context_compaction": {"model": "compactor-model"},
                "tiers": {"SIMPLE": "gpt-4o-mini"},
            }"#),
            None,
        ));
        scenario.team = team_input(&["gpt-4o-mini", "router-target", "compactor-model"], &["user-1"]);
        scenario.catalog.push(model("compactor-model"));
        scenario
    },
    created(None, &[("SIMPLE", vec!["gpt-4o-mini"])]),
)]
#[case::update_keeps_the_stored_configuration(
    world(update_patch(obj(r#"{"litellm_params": {}}"#))),
    updated("my-router")
)]
#[case::update_patch_overrides_the_default_model(
    world(update_patch(obj(
        r#"{"litellm_params": {"complexity_router_default_model": "router-target"}}"#,
    ))),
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
            obj(r#"{"model_name": "friendly-router", "litellm_params": {}}"#),
            row,
        ))
    },
    updated("friendly-router"),
)]
#[case::update_accepts_the_stored_model_name(
    {
        let row = with_public_name(stored_router(), "friendly-router");
        world(update_write(
            obj(r#"{"model_name": "my-router", "litellm_params": {}}"#),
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
            assert_denial(outcome, status, error_type, model);
        }
        Expect::Internal(message) => {
            panic!("the behavior table expects no read failure: {message}")
        }
        Expect::Cancelled => panic!("the behavior table expects no cancellation"),
    }
}
