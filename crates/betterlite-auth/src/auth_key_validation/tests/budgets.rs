use betterlite_error::error::{ErrorClass, ErrorContext};

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::alerts::BudgetAlertKind;
use crate::auth_key_validation::ports::Dependencies;
use crate::auth_key_validation::validate_resolved_virtual_key;
use crate::auth_request_models::RequestedModels;

use super::support::{DepsOptions, Harness, dec, dec_text, key, validation_request};

#[tokio::test]
async fn absent_stage_ports_preserve_validation() {
    let harness = Harness::new();
    harness.access.refuse("uninstalled access");
    harness.key_budget.fail("uninstalled key budget");
    harness.set_user("user-1", r#""model_max_budget":{"m":10}"#);
    harness
        .models
        .script(Some(RequestedModels::One("m".to_owned())));
    harness
        .models
        .script(Some(RequestedModels::One("m".to_owned())));
    let mut deps = harness.deps(DepsOptions::default());
    deps.access = None;
    deps.key_budget = None;
    deps.user_model_budget = None;
    deps.end_user_model_budget = None;
    let token = key(
        r#"{"token":"sk-optional","user_id":"user-1","model_max_budget":{"m":5},"end_user_id":"eu","end_user_model_max_budget":{"m":10}}"#,
    );
    let outcome = Box::pin(validate_resolved_virtual_key(
        &deps,
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(outcome.token.extra.provenance.via_virtual_key);
    assert_eq!(harness.log.events(), vec!["prefetch", "user"]);
    assert!(harness.key_budget.calls.lock().unwrap().is_empty());
    assert!(harness.user_model_budget.calls.lock().unwrap().is_empty());
    assert!(
        harness
            .end_user_model_budget
            .calls
            .lock()
            .unwrap()
            .is_empty()
    );
    Box::pin(absent_ports_still_expire(&deps)).await;
}

async fn absent_ports_still_expire(deps: &Dependencies<'_>) {
    let expired = key(r#"{"token":"sk-expired","expires":"2020-01-01T00:00:00Z"}"#);
    let failure = Box::pin(validate_resolved_virtual_key(
        &deps,
        validation_request(Some(expired)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::Proxy { exception, .. } = failure else {
        panic!("expiry still returns its typed failure without the stage ports");
    };
    assert_eq!(exception.error_type, "expired_key");
    assert_eq!(exception.code, "401");
}

#[tokio::test]
async fn threshold_hard_soft_budget_order() {
    let harness = Harness::new();
    harness.spend.script(dec(6));
    let token = key(
        r#"{"token":"sk-order","key_alias":"alias","spend":4.5,"max_budget":5,"soft_budget":4}"#,
    );
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::BudgetExceeded {
        message,
        status_code,
        llm_provider,
    } = error
    else {
        panic!("the hard budget must deny");
    };
    assert_eq!(status_code, Some(422_u16));
    assert_eq!(llm_provider, "");
    assert_eq!(
        message,
        "Budget has been exceeded! Key=alias Current cost: 6, Max budget: 5"
    );
    assert_eq!(harness.log.events(), vec!["alert", "spend", "alert"]);
    let alerts = harness.alerts.as_ref().unwrap().take();
    assert_eq!(alerts.len(), 2_usize);
    assert_eq!(alerts[0].kind, BudgetAlertKind::MaxBudgetAlert);
    assert_eq!(alerts[0].spend, dec_text("4.5"));
    assert_eq!(alerts[1].kind, BudgetAlertKind::TokenBudget);
    assert_eq!(alerts[1].spend, dec(6));
    assert_eq!(harness.spend.queries().len(), 1_usize);
}

#[tokio::test]
async fn hard_budget_llm_only() {
    Box::pin(management_route_skips_hard_budget()).await;
    Box::pin(llm_route_enforces_hard_budget()).await;
}

async fn management_route_skips_hard_budget() {
    let harness = Harness::new();
    let token = key(r#"{"token":"sk-route","spend":6,"max_budget":5,"soft_budget":4}"#);
    let mut request = validation_request(Some(token));
    request.route = "/key/info".to_owned();
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        request,
    ))
    .await
    .unwrap();
    assert!(harness.spend.queries().is_empty());
    let alerts = harness.alerts.as_ref().unwrap().take();
    assert_eq!(alerts.len(), 1_usize);
    assert_eq!(alerts[0].kind, BudgetAlertKind::SoftBudget);
}

async fn llm_route_enforces_hard_budget() {
    let harness = Harness::new();
    harness.spend.script(dec(6));
    let token = key(r#"{"token":"sk-route","spend":6,"max_budget":5,"soft_budget":4}"#);
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert!(matches!(error, AuthFailure::BudgetExceeded { .. }));
}

#[tokio::test]
async fn key_budget_prerequisites() {
    Box::pin(model_budget_without_database()).await;
    Box::pin(model_budget_absent()).await;
    Box::pin(model_budget_empty()).await;
    Box::pin(model_budget_without_token()).await;
    Box::pin(model_budget_without_model()).await;
    Box::pin(model_budget_multiple_models()).await;
}

async fn model_budget_without_database() {
    let harness = Harness::new();
    harness
        .models
        .script(Some(RequestedModels::One("m1".to_owned())));
    let token = key(r#"{"token":"sk-prereq","model_max_budget":{"m1":5}}"#);
    let options = DepsOptions {
        has_database: false,
        has_router: false,
    };
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(options),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(harness.key_budget.calls.lock().unwrap().is_empty());
}

async fn model_budget_absent() {
    let harness = Harness::new();
    harness
        .models
        .script(Some(RequestedModels::One("m1".to_owned())));
    let token = key(r#"{"token":"sk-prereq"}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(harness.key_budget.calls.lock().unwrap().is_empty());
}

async fn model_budget_empty() {
    let harness = Harness::new();
    harness
        .models
        .script(Some(RequestedModels::One("m1".to_owned())));
    let token = key(r#"{"token":"sk-prereq","model_max_budget":{}}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(harness.key_budget.calls.lock().unwrap().is_empty());
}

async fn model_budget_without_token() {
    let harness = Harness::new();
    harness
        .models
        .script(Some(RequestedModels::One("m1".to_owned())));
    let token = key(r#"{"model_max_budget":{"m1":5}}"#);
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "401: Invalid API key, no token associated"
    );
    assert!(harness.key_budget.calls.lock().unwrap().is_empty());
}

async fn model_budget_without_model() {
    let harness = Harness::new();
    let token = key(r#"{"token":"sk-prereq","model_max_budget":{"m1":5}}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(harness.key_budget.calls.lock().unwrap().is_empty());
}

async fn model_budget_multiple_models() {
    let harness = Harness::new();
    harness.models.script(Some(RequestedModels::Many(vec![
        "m1".to_owned(),
        "m2".to_owned(),
    ])));
    let token = key(r#"{"token":"sk-prereq","model_max_budget":{"m1":5,"m2":5}}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert_eq!(
        harness.key_budget.calls.lock().unwrap().clone(),
        vec!["m1", "m2"]
    );
    assert_eq!(harness.models.calls.lock().unwrap().len(), 2_usize);
}

#[tokio::test]
async fn fallback_recomputed_for_user_and_end_user() {
    let harness = Harness::new();
    harness.set_user("user-1", r#""model_max_budget":{"b":10}"#);
    harness
        .models
        .script(Some(RequestedModels::One("a".to_owned())));
    harness
        .models
        .script(Some(RequestedModels::One("b".to_owned())));
    let token = key(
        r#"{"token":"sk-fallback","user_id":"user-1","team_id":"team-fallback","model_max_budget":{"a":5},"end_user_id":"eu","end_user_model_max_budget":{"b":100}}"#,
    );
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert_eq!(harness.key_budget.calls.lock().unwrap().clone(), vec!["a"]);
    assert_eq!(
        harness.user_model_budget.calls.lock().unwrap().clone(),
        vec![vec!["user-1".to_owned(), "b".to_owned()]]
    );
    assert_eq!(
        harness.end_user_model_budget.calls.lock().unwrap().clone(),
        vec![("eu".to_owned(), "b".to_owned())]
    );
    assert_eq!(
        harness.models.calls.lock().unwrap().clone(),
        vec![
            Some("team-fallback".to_owned()),
            Some("team-fallback".to_owned())
        ]
    );
    assert!(outcome.token.extra.provenance.via_virtual_key);
}

#[tokio::test]
async fn limiter_false_returns_ignored() {
    let harness = Harness::new();
    harness.set_user("user-1", r#""model_max_budget":{"m":10}"#);
    harness
        .models
        .script(Some(RequestedModels::One("m".to_owned())));
    harness.end_user_model_budget.script(Ok(false));
    let token = key(
        r#"{"token":"sk-limiter","user_id":"user-1","end_user_id":"eu","end_user_model_max_budget":{"m":10}}"#,
    );
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert_eq!(
        harness.user_model_budget.calls.lock().unwrap().clone(),
        vec![vec!["user-1".to_owned(), "m".to_owned()]]
    );
    assert_eq!(
        harness.end_user_model_budget.calls.lock().unwrap().clone(),
        vec![("eu".to_owned(), "m".to_owned())]
    );
    assert!(outcome.token.extra.provenance.via_virtual_key);
}

#[tokio::test]
async fn user_limiter_error_maps_through_auth_failure() {
    let harness = Harness::new();
    harness.set_user("user-1", r#""model_max_budget":{"m":10}"#);
    harness
        .models
        .script(Some(RequestedModels::One("m".to_owned())));
    *harness.user_model_budget.failure.lock().unwrap() =
        Some(ErrorClass::Unclassified(Box::new(ErrorContext {
            message: "the user budget check failed".to_owned(),
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        })));
    let token = key(r#"{"token":"sk-user-error","user_id":"user-1"}"#);
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::Other { message, param } = error else {
        panic!("a plain limiter error maps through the handler's 401");
    };
    assert_eq!(message, "the user budget check failed");
    assert_eq!(param, None);
    assert_eq!(
        harness.user_model_budget.calls.lock().unwrap().clone(),
        vec![vec!["user-1".to_owned(), "m".to_owned()]]
    );
}

#[tokio::test]
async fn end_user_limiter_error_maps_through_auth_failure() {
    let harness = Harness::new();
    harness
        .models
        .script(Some(RequestedModels::One("m".to_owned())));
    harness
        .end_user_model_budget
        .script(Err(ErrorClass::Unclassified(Box::new(ErrorContext {
            message: "the end-user budget check failed".to_owned(),
            model: None,
            provider: None,
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        }))));
    let token = key(
        r#"{"token":"sk-end-user-error","user_id":"user-1","end_user_id":"eu","end_user_model_max_budget":{"m":10}}"#,
    );
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::Other { message, param } = error else {
        panic!("a plain limiter error maps through the handler's 401");
    };
    assert_eq!(message, "the end-user budget check failed");
    assert_eq!(param, None);
    assert_eq!(
        harness.end_user_model_budget.calls.lock().unwrap().clone(),
        vec![("eu".to_owned(), "m".to_owned())]
    );
}
