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
    *harness
        .sources
        .members
        .as_ref()
        .unwrap()
        .found
        .lock()
        .unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10}}"#,
    ));
    harness.budgets.spend.script(dec(3));
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .unwrap();
    assert!(outcome.token.extra.provenance.via_virtual_key);
    let members = harness.sources.members.as_ref().unwrap();
    assert_eq!(
        members.cached_calls.lock().unwrap().clone(),
        vec![("user-1".to_owned(), "team-1".to_owned())]
    );
    assert_eq!(
        members.find_calls.lock().unwrap().clone(),
        vec![("user-1".to_owned(), "team-1".to_owned())]
    );
    assert_eq!(members.remembers.lock().unwrap().clone(), vec![5.0_f64]);
    let queries = harness.budgets.spend.queries();
    assert_eq!(queries.len(), 1_usize);
    assert_eq!(queries[0].counter_key, "spend:team_member:user-1:team-1");
    assert_eq!(queries[0].fallback_spend, dec(2));
    assert_eq!(queries[0].max_budget, Some(dec(10)));
    assert!(!queries[0].fallback_authoritative);
    assert!(harness.sources.alerts.as_ref().unwrap().take().is_empty());
}

async fn member_cache_hit() {
    let harness = Harness::new();
    harness
        .sources
        .members
        .as_ref()
        .unwrap()
        .cached_answers
        .lock()
        .unwrap()
        .push_back(Ok(Some(membership(
            r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10}}"#,
        ))));
    harness.budgets.spend.script(dec(3));
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .unwrap();
    let members = harness.sources.members.as_ref().unwrap();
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
    let members = harness.sources.members.as_ref().unwrap();
    if let Some(fields) = budget {
        let text = format!(r#"{{"user_id":"user-1","team_id":"team-1",{fields}}}"#);
        *members.found.lock().unwrap() = Some(membership(&text));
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
        harness.budgets.spend.queries().is_empty(),
        "{budget:?} must skip the spend read"
    );
    let cached = members.cached_calls.lock().unwrap().clone();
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
    *harness
        .sources
        .members
        .as_ref()
        .unwrap()
        .found
        .lock()
        .unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10,"temp_budget_increase":5,"temp_budget_expiry":"2026-12-01T00:00:00+00:00"}}"#,
    ));
    harness.budgets.spend.script(dec(14));
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .unwrap();
    assert_eq!(harness.budgets.spend.queries()[0].max_budget, Some(dec(15)));
}

async fn member_at_effective_budget() {
    let harness = Harness::new();
    *harness
        .sources
        .members
        .as_ref()
        .unwrap()
        .found
        .lock()
        .unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10,"temp_budget_increase":5,"temp_budget_expiry":"2026-12-01T00:00:00+00:00"}}"#,
    ));
    harness.budgets.spend.script(dec(15));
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
    let members = harness.sources.members.as_ref().unwrap();
    *members.found.lock().unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":5}}"#,
    ));
    harness.budgets.spend.script(dec(5));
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
    assert_eq!(
        harness.log.events(),
        vec!["access", "prefetch", "user", "spend", "alert"]
    );
    let alerts = harness.sources.alerts.as_ref().unwrap().take();
    assert_eq!(alerts.len(), 1_usize);
    assert_eq!(alerts[0].kind, BudgetAlertKind::MaxBudgetAlert);
    assert_eq!(alerts[0].spend, dec(5));
    assert_eq!(alerts[0].user_id.as_deref(), Some("user-1"));
    assert_eq!(alerts[0].team_id.as_deref(), Some("team-1"));
}

#[derive(Clone, Copy)]
enum FailureSource {
    Counter,
    Unverifiable,
    CacheRead,
    Query,
    CacheWrite,
}

#[rstest]
#[case::counter(FailureSource::Counter, "the counter cache is down")]
#[case::unverifiable(FailureSource::Unverifiable, BUDGET_UNVERIFIABLE_DETAIL)]
#[case::cache_read(FailureSource::CacheRead, "the membership cache read failed")]
#[case::query(FailureSource::Query, "the membership query failed")]
#[case::cache_write(FailureSource::CacheWrite, "the membership cache write failed")]
#[tokio::test]
async fn member_read_decode_and_cache_errors_propagate(
    #[case] source: FailureSource,
    #[case] message: &str,
) {
    let harness = Harness::new();
    *harness
        .sources
        .members
        .as_ref()
        .unwrap()
        .found
        .lock()
        .unwrap() = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","litellm_budget_table":{"max_budget":10}}"#,
    ));
    inject_failure(&harness, source, message);
    let failure = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(member_token())),
    ))
    .await
    .unwrap_err();
    if matches!(source, FailureSource::Unverifiable) {
        let AuthFailure::Proxy { exception, .. } = *failure else {
            panic!("an unverifiable spend keeps the proxy 503");
        };
        assert_eq!(exception.code, "503");
        assert_eq!(exception.error_type, "auth_error");
        assert_eq!(exception.message, message);
    } else {
        assert_eq!(failure.to_string(), message);
    }
    if matches!(source, FailureSource::CacheWrite) {
        assert!(harness.budgets.spend.queries().is_empty());
    }
}

fn inject_failure(harness: &Harness, source: FailureSource, message: &str) {
    let members = harness.sources.members.as_ref().unwrap();
    match source {
        FailureSource::Counter => {
            harness
                .budgets
                .spend
                .script_error(CurrentSpendError::Cache(SpendReadFailure {
                    message: message.to_owned(),
                }));
        }
        FailureSource::Unverifiable => {
            harness
                .budgets
                .spend
                .script_error(CurrentSpendError::Unverifiable {
                    counter_key: "spend:team_member:user-1:team-1".to_owned(),
                });
        }
        FailureSource::CacheRead => {
            members
                .cached_answers
                .lock()
                .unwrap()
                .push_back(Err(AuthFailure::Other {
                    message: message.to_owned(),
                    param: None,
                }));
        }
        FailureSource::Query => *members.find_failure.lock().unwrap() = Some(message.to_owned()),
        FailureSource::CacheWrite => {
            *members.remember_failure.lock().unwrap() = Some(message.to_owned());
        }
    }
}
