use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::super::budget::check_budgets;
use super::super::wiring::SamplingContext;
use super::fakes::{
    Entities, Harness, keyed, model_context, no_context, string_list, team_row, text, token,
    user_row,
};

const MODEL: &str = "gpt-4o";
const DENIAL: &str = "Budget has been exceeded! Current cost: 1.5, Max budget: 1.0";
const ROUTE_PREFIX: &str =
    "Sampling denied: virtual key is not allowed to call /chat/completions. ";

#[tokio::test]
async fn budget_denial_is_wrapped_with_the_sampling_prefix() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    *harness.budget.denial.lock().unwrap() = Some(DENIAL.to_owned());
    let caller = keyed(&[("user_id", text("user-1"))]);
    let denial = check_budgets(MODEL, &no_context(), &wiring, &caller)
        .await
        .unwrap();
    assert_eq!(denial.code, -1);
    assert_eq!(denial.message, format!("Sampling denied: {DENIAL}"));
}

#[tokio::test]
async fn budget_check_receives_the_loaded_rows_and_the_model_body() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: Some(Ok(team_row("team-1", &["gpt-4o"]))),
            user: Some(Ok(user_row("user-1", &[]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("team_id", text("team-1")), ("user_id", text("user-1"))]);
    assert!(
        check_budgets(MODEL, &no_context(), &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    assert_eq!(observed.teams, vec![Some("team-1".to_owned())]);
    assert_eq!(observed.users, vec![Some("user-1".to_owned())]);
    assert_eq!(
        observed.paths,
        vec!["/mcp/sampling/createMessage".to_owned()]
    );
    assert_eq!(
        observed.bodies[0].get("model"),
        Some(&Json::Text(MODEL.to_owned()))
    );
}

#[tokio::test]
async fn failed_team_read_passes_no_team_row() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: Some(Err(())),
            user: Some(Ok(user_row("user-1", &[]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("team_id", text("team-1")), ("user_id", text("user-1"))]);
    assert!(
        check_budgets(MODEL, &no_context(), &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    assert_eq!(observed.teams, vec![None]);
    assert_eq!(observed.users, vec![Some("user-1".to_owned())]);
}

#[tokio::test]
async fn entities_absent_still_runs_the_budget_check() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("team_id", text("team-1")), ("user_id", text("user-1"))]);
    assert!(
        check_budgets(MODEL, &no_context(), &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    assert_eq!(observed.bodies.len(), 1);
    assert_eq!(observed.teams, vec![None]);
    assert_eq!(observed.users, vec![None]);
}

#[tokio::test]
async fn empty_identifiers_are_not_read() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: Some(Ok(team_row("team-1", &["gpt-4o"]))),
            user: Some(Ok(user_row("user-1", &[]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("team_id", text("")), ("user_id", text("user-1"))]);
    assert!(
        check_budgets(MODEL, &no_context(), &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    assert_eq!(observed.teams, vec![None]);
    assert_eq!(observed.users, vec![Some("user-1".to_owned())]);
}

#[tokio::test]
async fn missing_identifiers_are_not_read() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: Some(Ok(team_row("team-1", &["gpt-4o"]))),
            user: Some(Ok(user_row("user-1", &[]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = token(&[("api_key", text("sk-test"))]);
    assert!(
        check_budgets(MODEL, &no_context(), &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    assert_eq!(observed.teams, vec![None]);
    assert_eq!(observed.users, vec![None]);
}

#[tokio::test]
async fn empty_user_id_is_not_read() {
    let harness = {
        let mut built = Harness::default();
        built.entities = Some(Entities {
            team: None,
            user: Some(Ok(user_row("user-1", &[]))),
            project: None,
        });
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text(""))]);
    assert!(
        check_budgets(MODEL, &no_context(), &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    assert_eq!(observed.teams, vec![None]);
    assert_eq!(observed.users, vec![None]);
}

#[tokio::test]
async fn route_denial_short_circuits_the_budget_check() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("allowed_routes", string_list(&["/v1/models"]))]);
    let denial = check_budgets(MODEL, &no_context(), &wiring, &caller)
        .await
        .unwrap();
    assert_eq!(denial.code, -1);
    assert!(denial.message.starts_with(ROUTE_PREFIX));
    assert!(harness.budget.observed.lock().unwrap().bodies.is_empty());
}

#[tokio::test]
async fn an_allowed_route_still_runs_the_budget_check() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("allowed_routes", string_list(&["/chat/completions"]))]);
    assert!(
        check_budgets(MODEL, &no_context(), &wiring, &caller)
            .await
            .is_none()
    );
    assert_eq!(harness.budget.observed.lock().unwrap().bodies.len(), 1);
}

#[tokio::test]
async fn header_tags_are_merged_before_the_budget_check() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let headers = vec![("x-litellm-tags".to_owned(), "a,b".to_owned())];
    let context = SamplingContext {
        raw_headers: Some(&headers),
        client_ip: None,
    };
    assert!(
        check_budgets(MODEL, &context, &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    let mut bucket = IndexMap::new();
    bucket.insert(
        "tags".to_owned(),
        Json::List(vec![Json::Text("a".to_owned()), Json::Text("b".to_owned())]),
    );
    assert_eq!(
        observed.bodies[0].get("metadata"),
        Some(&Json::Object(bucket))
    );
}

#[tokio::test]
async fn headers_and_client_ip_reach_the_synthetic_request() {
    let harness = Harness::default();
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let headers = vec![("x-custom".to_owned(), "v".to_owned())];
    let context = SamplingContext {
        raw_headers: Some(&headers),
        client_ip: Some("203.0.113.7"),
    };
    assert!(
        check_budgets(MODEL, &context, &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    assert_eq!(
        observed.headers,
        vec![vec![
            "content-type: application/json".to_owned(),
            "x-custom: v".to_owned(),
            "x-forwarded-for: 203.0.113.7".to_owned(),
        ]]
    );
}

#[tokio::test]
async fn transport_exclusions_drop_headers_from_the_synthetic_request() {
    let harness = {
        let mut built = Harness::default();
        built.exclusions = vec!["x-litellm-tags".to_owned()];
        built
    };
    let models = model_context(&harness);
    let wiring = harness.wiring(&models, None);
    let caller = keyed(&[("user_id", text("user-1"))]);
    let headers = vec![("x-litellm-tags".to_owned(), "a,b".to_owned())];
    let context = SamplingContext {
        raw_headers: Some(&headers),
        client_ip: None,
    };
    assert!(
        check_budgets(MODEL, &context, &wiring, &caller)
            .await
            .is_none()
    );
    let observed = harness.budget.observed.lock().unwrap();
    assert_eq!(
        observed.headers,
        vec![vec!["content-type: application/json".to_owned()]]
    );
    assert!(observed.bodies[0].get("metadata").is_none());
}
