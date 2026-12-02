use betterlite_db::identity_rows::end_user::{LiteLLMEndUserTable, Region};
use secrecy::ExposeSecret as _;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::validate_resolved_virtual_key;
use crate::auth_model_budgets::end_user::EndUserParams;
use crate::auth_request_models::RequestedModels;

use super::support::{
    ADMIN_NAME, DepsOptions, Harness, dec, dec_text, key, payload, validation_request,
};

fn end_user(text: &str) -> LiteLLMEndUserTable {
    serde_json::from_str(text).expect("the fixture end user parses")
}

#[tokio::test]
async fn zero_cost_still_loads_global_spend_and_alerts() {
    let mut harness = Harness::new();
    harness.zero_cost.zero = true;
    harness
        .models
        .script(Some(RequestedModels::One("free-model".to_owned())));
    harness.global_max_budget = dec(100);
    *harness.global_spend.as_ref().unwrap().spend.lock().unwrap() = Some(dec(50));
    let token = key(
        r#"{"token":"sk-free","spend":10,"max_budget":5,"team_member_spend":1,"user_id":"user-1","team_id":"team-1"}"#,
    );
    let options = DepsOptions {
        has_database: true,
        has_router: true,
    };
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(options),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(harness.spend.queries().is_empty());
    assert_eq!(
        *harness.global_spend.as_ref().unwrap().calls.lock().unwrap(),
        1_usize
    );
    assert_eq!(
        harness
            .proxy_alerts
            .as_ref()
            .unwrap()
            .events
            .lock()
            .unwrap()
            .len(),
        1_usize
    );
    let members = harness.members.as_ref().unwrap();
    assert!(members.cached_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn global_alert_payload() {
    Box::pin(configured_global_alert()).await;
    Box::pin(zero_global_budget()).await;
    Box::pin(global_budget_without_database()).await;
    Box::pin(unknown_global_spend()).await;
}

async fn configured_global_alert() {
    let mut harness = Harness::new();
    harness.global_max_budget = dec(100);
    *harness.global_spend.as_ref().unwrap().spend.lock().unwrap() = Some(dec(50));
    let token = key(r#"{"token":"sk-global","team_id":"team-1"}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    let events = harness
        .proxy_alerts
        .as_ref()
        .unwrap()
        .events
        .lock()
        .unwrap();
    assert_eq!(events.len(), 1_usize);
    let event = &events[0];
    assert_eq!(
        event
            .token
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        Some("sk-global".to_owned())
    );
    assert_eq!(event.spend, dec(50));
    assert_eq!(event.max_budget, dec(100));
    assert_eq!(event.user_id, ADMIN_NAME);
    assert_eq!(event.team_id.as_deref(), Some("team-1"));
    drop(events);
}

async fn zero_global_budget() {
    let harness = Harness::new();
    *harness.global_spend.as_ref().unwrap().spend.lock().unwrap() = Some(dec(50));
    let token = key(r#"{"token":"sk-global"}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(
        harness
            .proxy_alerts
            .as_ref()
            .unwrap()
            .events
            .lock()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        *harness.global_spend.as_ref().unwrap().calls.lock().unwrap(),
        0_usize
    );
}

async fn global_budget_without_database() {
    let mut harness = Harness::new();
    harness.global_max_budget = dec(100);
    *harness.global_spend.as_ref().unwrap().spend.lock().unwrap() = Some(dec(50));
    let options = DepsOptions {
        has_database: false,
        has_router: false,
    };
    let token = key(r#"{"token":"sk-global"}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(options),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(
        harness
            .proxy_alerts
            .as_ref()
            .unwrap()
            .events
            .lock()
            .unwrap()
            .is_empty()
    );
}

async fn unknown_global_spend() {
    let mut harness = Harness::new();
    harness.global_max_budget = dec(100);
    let token = key(r#"{"token":"sk-global"}"#);
    Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(
        harness
            .proxy_alerts
            .as_ref()
            .unwrap()
            .events
            .lock()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn null_token_and_missing_internal_token_errors() {
    Box::pin(absent_token_error()).await;
    Box::pin(missing_internal_key_error()).await;
}

async fn absent_token_error() {
    let harness = Harness::new();
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(None),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    assert_eq!(error.to_string(), "Invalid proxy server token passed");
    assert!(harness.log.events().is_empty());
    assert!(harness.service.events.lock().unwrap().is_empty());
}

async fn missing_internal_key_error() {
    let harness = Harness::new();
    let token = key(r#"{"user_id":"user-1"}"#);
    let error = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .map_err(|failure| *failure)
    .unwrap_err();
    let AuthFailure::Http {
        detail,
        status_code,
        invalid_virtual_key,
        ..
    } = error
    else {
        panic!("a token without its key text is a 401 HTTPException");
    };
    assert_eq!(status_code, 401_u16);
    assert_eq!(detail, "Invalid API key, no token associated");
    assert!(!invalid_virtual_key);
    assert!(harness.service.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn result_excludes_null_and_token_carries_throttle() {
    let mut harness = Harness::new();
    harness.throttle_pct = Some(0.5_f64);
    harness.spend.script(dec(6));
    let token = key(
        r#"{"token":"sk-result","spend":6,"max_budget":5,"key_alias":"alias","user_email":null,"metadata":{"throttle_on_budget_exceeded":true},"tpm_limit":10}"#,
    );
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert_eq!(
        outcome.token.extra.budget_throttle_pct,
        Some(dec_text("0.5"))
    );
    assert_eq!(
        outcome
            .token
            .extra
            .api_key
            .0
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        Some("sk-result".to_owned())
    );
    assert!(outcome.token.view.token.token.is_none());
    assert_eq!(outcome.token.view.token.spend, dec(6));
    assert_eq!(outcome.token.view.token.key_alias.as_deref(), Some("alias"));
    assert_eq!(outcome.token.extra.user_email, None);
    assert_eq!(harness.service.events.lock().unwrap().len(), 1_usize);
}

#[tokio::test]
async fn end_user_overlay_requires_row() {
    let params = EndUserParams {
        end_user_id: Some("eu".to_owned()),
        end_user_tpm_limit: Some(5_i64),
        end_user_rpm_limit: Some(6_i64),
        end_user_tpd_limit: Some(7_i64),
        end_user_max_budget: Some(dec(9)),
        end_user_model_max_budget: Some(payload(r#"{"m":1}"#).0),
        allowed_model_region: Some(Region::Eu),
    };
    Box::pin(end_user_without_row(&params)).await;
    Box::pin(end_user_with_row(&params)).await;
}

async fn end_user_without_row(params: &EndUserParams) {
    let harness = Harness::new();
    let token = key(
        r#"{"token":"sk-end-user","end_user_id":"token-eu","end_user_tpm_limit":1,"allowed_model_region":"us"}"#,
    );
    let mut request = validation_request(Some(token));
    request.end_user_params = params.clone();
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        request,
    ))
    .await
    .unwrap();
    assert_eq!(outcome.token.view.end_user_id.as_deref(), Some("token-eu"));
    assert_eq!(outcome.token.view.end_user_tpm_limit, Some(1_i64));
    assert!(matches!(
        outcome.token.extra.allowed_model_region.as_ref(),
        Some(Region::Us)
    ));
}

async fn end_user_with_row(params: &EndUserParams) {
    let harness = Harness::new();
    let token = key(
        r#"{"token":"sk-end-user","end_user_id":"token-eu","end_user_tpm_limit":1,"allowed_model_region":"us"}"#,
    );
    let mut request = validation_request(Some(token));
    request.end_user_params = params.clone();
    request.end_user_object = Some(end_user(
        r#"{"user_id":"eu","blocked":false,"object_permission":{"object_permission_id":"perm-eu"}}"#,
    ));
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        request,
    ))
    .await
    .unwrap();
    assert_eq!(outcome.token.view.end_user_id.as_deref(), Some("eu"));
    assert_eq!(outcome.token.view.end_user_tpm_limit, Some(5_i64));
    assert_eq!(outcome.token.view.end_user_rpm_limit, Some(6_i64));
    assert_eq!(outcome.token.view.end_user_tpd_limit, Some(7_i64));
    assert_eq!(outcome.token.view.end_user_max_budget, Some(dec(9)));
    assert_eq!(
        outcome.token.view.end_user_model_max_budget,
        Some(payload(r#"{"m":1}"#))
    );
    assert!(matches!(
        outcome.token.extra.allowed_model_region.as_ref(),
        Some(Region::Eu)
    ));
    assert_eq!(
        outcome
            .token
            .extra
            .end_user_object_permission
            .as_ref()
            .map(|permission| permission.object_permission_id.as_str()),
        Some("perm-eu")
    );
}

#[tokio::test]
async fn returned_object_marks_virtual_key_without_common_checks() {
    Box::pin(zero_cost_provenance()).await;
    Box::pin(optional_ports_provenance()).await;
}

async fn zero_cost_provenance() {
    let mut harness = Harness::new();
    harness.zero_cost.zero = true;
    harness
        .models
        .script(Some(RequestedModels::One("free-model".to_owned())));
    let token = key(r#"{"token":"sk-marked"}"#);
    let options = DepsOptions {
        has_database: true,
        has_router: true,
    };
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(options),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(outcome.token.extra.provenance.via_virtual_key);
    assert!(!outcome.token.extra.provenance.authenticated_by_custom_auth);
    assert!(harness.spend.queries().is_empty());
    let events = harness.service.events.lock().unwrap();
    assert_eq!(events.len(), 1_usize);
    assert_eq!(events[0].route, "/chat/completions");
}

async fn optional_ports_provenance() {
    let base = Harness::new();
    let harness = Harness {
        lookup: None,
        members: None,
        alerts: None,
        teams: None,
        permissions: None,
        projects: None,
        global_spend: None,
        proxy_alerts: None,
        ..base
    };
    let token = key(r#"{"token":"sk-marked"}"#);
    let outcome = Box::pin(validate_resolved_virtual_key(
        &harness.deps(DepsOptions::default()),
        validation_request(Some(token)),
    ))
    .await
    .unwrap();
    assert!(outcome.token.extra.provenance.via_virtual_key);
    assert_eq!(harness.log.events(), vec!["access", "prefetch"]);
}
