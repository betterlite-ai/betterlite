use rstest::rstest;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::validate_resolved_virtual_key;
use crate::auth_request_models::RequestedModels;

use super::support::{DepsOptions, Harness, dec, key, payload, validation_request};

#[tokio::test]
async fn temp_increase_before_blocked_key() {
    let harness = Harness::new();
    Box::pin(invalid_temp_budget_before_block(&harness)).await;
    Box::pin(valid_temp_budget_before_block(&harness)).await;
    Box::pin(temp_budget_applied(&harness)).await;
}

async fn invalid_temp_budget_before_block(harness: &Harness) {
    let blocked = key(
        r#"{"token":"sk-blocked","blocked":true,"max_budget":10,"metadata":{"temp_budget_increase":5,"temp_budget_expiry":"not-a-date"}}"#,
    );
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(blocked)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the temporary budget expiry is not an ISO 8601 timestamp"
    );
}

async fn valid_temp_budget_before_block(harness: &Harness) {
    let blocked = key(
        r#"{"token":"sk-blocked","blocked":true,"max_budget":10,"metadata":{"temp_budget_increase":5,"temp_budget_expiry":"2026-12-01T00:00:00+00:00"}}"#,
    );
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(blocked)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Key is blocked. Update via `/key/unblock` if you're an admin."
    );
}

async fn temp_budget_applied(harness: &Harness) {
    let adjusted = key(
        r#"{"token":"sk-adjusted","max_budget":10,"metadata":{"temp_budget_increase":5,"temp_budget_expiry":"2026-12-01T00:00:00+00:00"}}"#,
    );
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(adjusted)),
    ))
    .await
    .unwrap();
    assert_eq!(outcome.token.view.token.max_budget, Some(dec(15)));
}

#[tokio::test]
async fn access_before_prefetch_before_user_lookup() {
    Box::pin(access_granted_order()).await;
    Box::pin(access_denied_order()).await;
}

async fn access_granted_order() {
    let harness = Harness::new();
    harness.set_user("user-1", "");
    let token = key(r#"{"token":"sk-order","user_id":"user-1"}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert_eq!(harness.log.events(), vec!["access", "prefetch", "user"]);
}

async fn access_denied_order() {
    let harness = Harness::new();
    harness.access.refuse("access denied");
    let token = key(r#"{"token":"sk-order","user_id":"user-1"}"#);
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(error.to_string(), "access denied");
    assert_eq!(harness.log.events(), vec!["access"]);
    assert!(harness.store.find_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn user_lookup_failure_debug_and_no_upsert() {
    let harness = Harness::new();
    harness
        .store
        .failures
        .lock()
        .unwrap()
        .insert("find_by_id", "the user database is down".to_owned());
    let token = key(r#"{"token":"sk-user-failure","user_id":"user-1"}"#);
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert_eq!(
        harness.store.find_calls.lock().unwrap().clone(),
        vec![("user-1".to_owned(), false)]
    );
    assert_eq!(*harness.store.create_calls.lock().unwrap(), 0_usize);
    assert!(outcome.token.extra.user_model_max_budget.is_none());
    assert!(outcome.token.extra.user_email.is_none());
    assert!(harness.cache.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_user_model_budget_refresh() {
    let harness = Harness::new();
    harness.set_user("user-1", r#""model_max_budget":{"gpt-4":10}"#);
    let token = key(r#"{"token":"sk-live","user_id":"user-1","model_max_budget":{"stale":1}}"#);
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert_eq!(
        outcome.token.extra.user_model_max_budget,
        Some(payload(r#"{"gpt-4":10}"#))
    );
    assert_eq!(outcome.token.extra.user_email, None);
    let writes = harness.cache.writes.lock().unwrap().clone();
    assert_eq!(writes.len(), 1_usize);
    assert_eq!(writes[0].1.to_bits(), 60.0_f64.to_bits());
}

#[rstest]
#[case::exact_false(r#""scim_active":false"#, true)]
#[case::exact_true(r#""scim_active":true"#, false)]
#[case::false_text(r#""scim_active":"false""#, false)]
#[case::zero(r#""scim_active":0"#, false)]
#[case::null(r#""scim_active":null"#, false)]
#[tokio::test]
async fn scim_exact_false_only(#[case] metadata: &str, #[case] inactive: bool) {
    let harness = Harness::new();
    harness.set_user("user-1", &format!(r#""metadata":{{{metadata}}}"#));
    let token = key(r#"{"token":"sk-scim","user_id":"user-1"}"#);
    let result = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await;
    match result {
        Ok(outcome) => {
            assert!(!inactive, "{metadata} must reject the key");
            assert!(outcome.token.extra.provenance.via_virtual_key);
        }
        Err(error) => {
            assert!(inactive, "{metadata} is not the exact inactive marker");
            assert_eq!(
                error.to_string(),
                "User=user-1 has been deactivated via SCIM. Keys owned by this user cannot be used."
            );
        }
    }
}

#[tokio::test]
async fn zero_cost_info_skips_budgets_not_expiry() {
    let options = DepsOptions {
        has_database: true,
        has_router: true,
    };

    Box::pin(zero_cost_skips_budgets(options)).await;
    Box::pin(zero_cost_checks_expiry(options)).await;
}

async fn zero_cost_skips_budgets(options: DepsOptions) {
    let mut harness = Harness::new();
    harness.zero_cost.zero = true;
    harness
        .models
        .script(Some(RequestedModels::One("free-model".to_owned())));
    let token = key(
        r#"{"token":"sk-free","spend":10,"max_budget":5,"team_member_spend":1,"user_id":"user-1","team_id":"team-1","expires":"2026-12-01T00:00:00+00:00"}"#,
    );
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(options),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(harness.spend.queries().is_empty());
    assert!(harness.key_budget.calls.lock().unwrap().is_empty());
    assert!(
        harness
            .members
            .as_ref()
            .unwrap()
            .cached_calls
            .lock()
            .unwrap()
            .is_empty()
    );
    assert!(harness.alerts.as_ref().unwrap().take().is_empty());
    assert!(outcome.token.extra.provenance.via_virtual_key);
}

async fn zero_cost_checks_expiry(options: DepsOptions) {
    let mut harness = Harness::new();
    harness.zero_cost.zero = true;
    harness
        .models
        .script(Some(RequestedModels::One("free-model".to_owned())));
    let token = key(r#"{"token":"sk-free","expires":"2026-05-01T00:00:00+00:00"}"#);
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(options),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::Proxy { exception, .. } = error else {
        panic!("an expired key must be a ProxyException");
    };
    assert_eq!(exception.error_type, "expired_key");
    assert_eq!(exception.code, "401");
}

#[tokio::test]
async fn store_failure_keeps_the_lookup_event() {
    let harness = Harness::new();
    harness
        .store
        .failures
        .lock()
        .unwrap()
        .insert("find_by_id", "user lookup down".to_owned());
    let token = key(r#"{"token":"sk-log","user_id":"user-1"}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert_eq!(harness.log.events(), vec!["access", "prefetch", "user"]);
}
