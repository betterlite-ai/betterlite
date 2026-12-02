use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use rstest::rstest;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::alerts::BudgetAlertKind;
use crate::auth_key_budgets::spend::SpendReadFailure;
use crate::auth_key_validation::validate_resolved_virtual_key;
use crate::current_spend::{BUDGET_UNVERIFIABLE_DETAIL, CurrentSpendError};

use crate::resolved_key::auth::UserAPIKeyAuth;

use super::support::{DepsOptions, Harness, dec, key, validation_request};

fn membership(text: &str) -> LiteLLMTeamMembership {
    serde_json::from_str(text).expect("the fixture membership parses")
}

fn member_token() -> UserAPIKeyAuth {
    key(
        r#"{"token":"sk-member","user_id":"user-1","team_id":"team-1","team_alias":"team-alias","org_id":"org-1","team_member_spend":2}"#,
    )
}

#[tokio::test]
async fn member_cache_miss_query_and_five_second_ttl() {
    Box::pin(member_cache_miss()).await;
    Box::pin(member_cache_hit()).await;
}

async fn member_cache_miss() {
    let harness = Harness::new();
    *harness.members.as_ref().unwrap().found.lock().unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10}}"#,
    ));
    harness.spend.script(dec(3));
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .unwrap();
    assert!(outcome.token.extra.provenance.via_virtual_key);
    let members = harness.members.as_ref().unwrap();
    assert_eq!(
        members.cached_calls.lock().unwrap().clone(),
        vec![("user-1".to_owned(), "team-1".to_owned())]
    );
    assert_eq!(
        members.find_calls.lock().unwrap().clone(),
        vec![("user-1".to_owned(), "team-1".to_owned())]
    );
    assert_eq!(members.remembers.lock().unwrap().clone(), vec![5.0_f64]);
    let queries = harness.spend.queries();
    assert_eq!(queries.len(), 1_usize);
    assert_eq!(queries[0].counter_key, "spend:team_member:user-1:team-1");
    assert_eq!(queries[0].fallback_spend, dec(2));
    assert_eq!(queries[0].max_budget, Some(dec(10)));
    assert!(!queries[0].fallback_authoritative);
    assert!(harness.alerts.as_ref().unwrap().take().is_empty());
}

async fn member_cache_hit() {
    let harness = Harness::new();
    harness
        .members
        .as_ref()
        .unwrap()
        .cached_answers
        .lock()
        .unwrap()
        .push_back(Ok(Some(membership(
            r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10}}"#,
        ))));
    harness.spend.script(dec(3));
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .unwrap();
    let members = harness.members.as_ref().unwrap();
    assert!(members.find_calls.lock().unwrap().is_empty());
    assert!(members.remembers.lock().unwrap().is_empty());
}

#[rstest]
#[case::missing_context(
    key(r#"{"token":"sk-member","team_member_spend":2,"team_id":"team-1"}"#),
    None,
    true
)]
#[case::null_budget(member_token(), Some(r#""litellm_budget_table":null"#), true)]
#[case::zero_budget(
    member_token(),
    Some(r#""litellm_budget_table":{"max_budget":0}"#),
    true
)]
#[case::absent_budget(member_token(), Some(r#""litellm_budget_table":{}"#), true)]
#[case::no_database(member_token(), None, false)]
#[tokio::test]
async fn member_missing_context_and_nonpositive_budget_skip(
    #[case] token: UserAPIKeyAuth,
    #[case] budget: Option<&str>,
    #[case] has_database: bool,
) {
    let harness = Harness::new();
    if let Some(fields) = budget {
        let text = format!(r#"{{"user_id":"user-1","team_id":"team-1",{fields}}}"#);
        *harness.members.as_ref().unwrap().found.lock().unwrap() = Some(membership(&text));
    }
    let options = DepsOptions {
        has_database,
        has_router: false,
    };
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(options),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(
        harness.spend.queries().is_empty(),
        "{budget:?} must skip the spend read"
    );
    let cached = harness
        .members
        .as_ref()
        .unwrap()
        .cached_calls
        .lock()
        .unwrap()
        .clone();
    match budget {
        Some(_) => assert!(
            !cached.is_empty(),
            "a found membership is read through the cache"
        ),
        None => assert!(
            cached.is_empty(),
            "the check returns before the membership cache"
        ),
    }
}

#[tokio::test]
async fn member_effective_temp_budget() {
    Box::pin(member_below_effective_budget()).await;
    Box::pin(member_at_effective_budget()).await;
}

async fn member_below_effective_budget() {
    let harness = Harness::new();
    *harness.members.as_ref().unwrap().found.lock().unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10,"temp_budget_increase":5,"temp_budget_expiry":"2026-12-01T00:00:00+00:00"}}"#,
    ));
    harness.spend.script(dec(14));
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .unwrap();
    assert_eq!(harness.spend.queries()[0].max_budget, Some(dec(15)));
}

async fn member_at_effective_budget() {
    let harness = Harness::new();
    *harness.members.as_ref().unwrap().found.lock().unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10,"temp_budget_increase":5,"temp_budget_expiry":"2026-12-01T00:00:00+00:00"}}"#,
    ));
    harness.spend.script(dec(15));
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::BudgetExceeded {
        status_code,
        message,
        ..
    } = error
    else {
        panic!("the effective team-member budget must deny at equality");
    };
    assert_eq!(status_code, Some(422_u16));
    assert_eq!(
        message,
        "Budget has been exceeded! TeamMember=user-1:team-1 Current cost: 15, Max budget: 15"
    );
}

#[tokio::test]
async fn member_counter_equality_alert_then_error() {
    let harness = Harness::new();
    *harness.members.as_ref().unwrap().found.lock().unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":5}}"#,
    ));
    harness.spend.script(dec(5));
    let token = key(
        r#"{"token":"sk-member","user_id":"user-1","team_id":"team-1","team_member_spend":2,"team_metadata":{"team_member_max_budget_alert_emails":{"50":["owner@example.com"]}}}"#,
    );
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::BudgetExceeded {
        status_code,
        message,
        ..
    } = error
    else {
        panic!("the team-member counter at its maximum must deny");
    };
    assert_eq!(status_code, Some(422_u16));
    assert_eq!(
        message,
        "Budget has been exceeded! TeamMember=user-1:team-1 Current cost: 5, Max budget: 5"
    );
    assert_eq!(harness.log.events(), vec!["spend", "alert"]);
    let alerts = harness.alerts.as_ref().unwrap().take();
    assert_eq!(alerts.len(), 1_usize);
    assert_eq!(alerts[0].kind, BudgetAlertKind::MaxBudgetAlert);
    assert_eq!(alerts[0].spend, dec(5));
    assert_eq!(alerts[0].user_id.as_deref(), Some("user-1"));
    assert_eq!(alerts[0].team_id.as_deref(), Some("team-1"));
}

#[tokio::test]
async fn member_read_decode_and_cache_errors_propagate() {
    Box::pin(member_counter_failure()).await;
    Box::pin(member_unverifiable_spend()).await;
    Box::pin(member_cache_read_failure()).await;
    Box::pin(member_query_failure()).await;
    Box::pin(member_cache_write_failure()).await;
}

async fn member_counter_failure() {
    let harness = Harness::new();
    *harness.members.as_ref().unwrap().found.lock().unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10}}"#,
    ));
    harness
        .spend
        .script_error(CurrentSpendError::Cache(SpendReadFailure {
            message: "the counter cache is down".to_owned(),
        }));
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(error.to_string(), "the counter cache is down");
}

async fn member_unverifiable_spend() {
    let harness = Harness::new();
    *harness.members.as_ref().unwrap().found.lock().unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10}}"#,
    ));
    harness.spend.script_error(CurrentSpendError::Unverifiable {
        counter_key: "spend:team_member:user-1:team-1".to_owned(),
    });
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::Proxy { exception, .. } = error else {
        panic!("an unverifiable spend must keep the proxy 503");
    };
    assert_eq!(exception.code, "503");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.message, BUDGET_UNVERIFIABLE_DETAIL);
}

async fn member_cache_read_failure() {
    let harness = Harness::new();
    harness
        .members
        .as_ref()
        .unwrap()
        .cached_answers
        .lock()
        .unwrap()
        .push_back(Err(AuthFailure::Other {
            message: "the membership cache read failed".to_owned(),
            param: None,
        }));
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(error.to_string(), "the membership cache read failed");
}

async fn member_query_failure() {
    let harness = Harness::new();
    *harness
        .members
        .as_ref()
        .unwrap()
        .find_failure
        .lock()
        .unwrap() = Some("the membership query failed".to_owned());
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(error.to_string(), "the membership query failed");
}

async fn member_cache_write_failure() {
    let harness = Harness::new();
    *harness.members.as_ref().unwrap().found.lock().unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10}}"#,
    ));
    *harness
        .members
        .as_ref()
        .unwrap()
        .remember_failure
        .lock()
        .unwrap() = Some("the membership cache write failed".to_owned());
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(error.to_string(), "the membership cache write failed");
    assert!(harness.spend.queries().is_empty());
}
