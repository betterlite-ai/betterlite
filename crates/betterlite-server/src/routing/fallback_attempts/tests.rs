#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_grants::source_adapter::user_api_key_auth_from_request;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_router::fallback_attempts::hops::{
    FallbackAccessCheck as _, FallbackBudgetCheck as _, HopCheck,
};
use betterlite_router::router_predicates::JsonMap;
use clap::Parser;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{FallbackAccess, FallbackBudget};
use crate::routes::tests::state_for;

const NARROW_KEY: &str =
    r#"{"metadata":{"user_api_key_auth":{"token":"sk-narrow","models":["gpt-4o"]}}}"#;
const WIDE_KEY: &str = r#"{"metadata":{"user_api_key_auth":{"token":"sk-wide","models":["gpt-4o","fallback-group"]}}}"#;
const PROVIDER_KEY: &str =
    r#"{"metadata":{"user_api_key_auth":{"token":"sk-provider","models":["openai/*"]}}}"#;
const SECONDARY_KEY: &str = r#"{"metadata":{},"litellm_metadata":{"user_api_key_auth":{"token":"sk-secondary","spend":100.0,"max_budget":50.0,"models":["gpt-4o"]}}}"#;
const SPENT_KEY: &str =
    r#"{"metadata":{"user_api_key_auth":{"token":"sk-spent","spend":100.0,"max_budget":50.0}}}"#;
const UNCAPPED_KEY: &str = r#"{"metadata":{"user_api_key_auth":{"token":"sk-uncapped"}}}"#;
const NO_KEY: &str = r#"{"model":"fallback-group"}"#;
const FALLBACK_GROUP: &str = "fallback-group";
const ALLOWED_MODEL: &str = "gpt-4o";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> PostgresFixture {
    let url = Environment::parse_from(["fallback-attempts-tests"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements()
        .await
        .expect("the pinned schema provides statements");
    PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("a Postgres database fixture")
}

fn config(database_url: &SecretString, extra: &str) -> Config {
    let text = format!(
        "general_settings:\n  database_url: {}\n{extra}",
        database_url.expose_secret()
    );
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&text)
    .expect("the test config loads")
}

fn request_of(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the hop request parses")
}

// the key authentication resolved, decoded from the same wire shape a body would carry
fn caller(text: &str) -> UserAPIKeyAuth {
    let request = serde_json::from_str(text).expect("the key request parses");
    user_api_key_auth_from_request(&request).expect("the text names a key")
}

#[tokio::test]
async fn access_refuses_a_narrow_key_when_enforced() {
    let fixture = database().await;
    let state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_model_access: true\n",
    ));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let body = request_of(NO_KEY);
    let narrow = caller(NARROW_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&narrow),
    };
    assert!(access.authorized(ALLOWED_MODEL, &hop).await);
    assert!(!access.authorized(FALLBACK_GROUP, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn access_applies_the_configured_model_group_alias() {
    let fixture = database().await;
    let state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_model_access: true\nrouter_settings:\n  model_group_alias:\n    fallback-group: gpt-4o\n",
    ));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let body = request_of(NO_KEY);
    let narrow = caller(NARROW_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&narrow),
    };
    assert!(access.authorized(FALLBACK_GROUP, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn access_applies_the_global_model_alias_map() {
    let fixture = database().await;
    let state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_model_access: true\nlitellm_settings:\n  model_alias_map:\n    fallback-group: gpt-4o\n",
    ));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let body = request_of(NO_KEY);
    let narrow = caller(NARROW_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&narrow),
    };
    assert!(access.authorized(FALLBACK_GROUP, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn access_infers_a_provider_with_the_bundled_catalog() {
    let fixture = database().await;
    let state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_model_access: true\n",
    ));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let body = request_of(NO_KEY);
    let provider = caller(PROVIDER_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&provider),
    };
    assert!(access.authorized(ALLOWED_MODEL, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn access_flag_is_read_on_every_call() {
    let fixture = database().await;
    let disabled = state_for(&config(&fixture.options.url, ""));
    let enforced = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_model_access: true\n",
    ));
    let mut access = FallbackAccess {
        state: Arc::downgrade(&disabled),
    };
    let body = request_of(NO_KEY);
    let narrow = caller(NARROW_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&narrow),
    };
    assert!(access.authorized(FALLBACK_GROUP, &hop).await);
    access.state = Arc::downgrade(&enforced);
    assert!(!access.authorized(FALLBACK_GROUP, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn access_passes_a_request_without_a_key() {
    let fixture = database().await;
    let state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_model_access: true\n",
    ));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let keyless = request_of(NO_KEY);
    let hop = HopCheck {
        request: &keyless,
        caller: None,
    };
    assert!(access.authorized(FALLBACK_GROUP, &hop).await);
    assert_eq!(Arc::strong_count(&state), 1);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn budget_refuses_an_over_budget_key_by_default() {
    let fixture = database().await;
    let state = state_for(&config(&fixture.options.url, ""));
    let budget = FallbackBudget {
        state: Arc::downgrade(&state),
    };
    let body = request_of(NO_KEY);
    let spent = caller(SPENT_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&spent),
    };
    assert!(!budget.within_budget(FALLBACK_GROUP, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn budget_passes_when_enforcement_is_turned_off() {
    let fixture = database().await;
    let state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_budget: false\n",
    ));
    let budget = FallbackBudget {
        state: Arc::downgrade(&state),
    };
    let body = request_of(NO_KEY);
    let spent = caller(SPENT_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&spent),
    };
    assert!(budget.within_budget(FALLBACK_GROUP, &hop).await);
    assert_eq!(Arc::strong_count(&state), 1);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn budget_flag_is_read_on_every_call() {
    let fixture = database().await;
    let disabled = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_budget: false\n",
    ));
    let enforced = state_for(&config(&fixture.options.url, ""));
    let mut budget = FallbackBudget {
        state: Arc::downgrade(&disabled),
    };
    let body = request_of(NO_KEY);
    let spent = caller(SPENT_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&spent),
    };
    assert!(budget.within_budget(FALLBACK_GROUP, &hop).await);
    budget.state = Arc::downgrade(&enforced);
    assert!(!budget.within_budget(FALLBACK_GROUP, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn budget_passes_a_request_without_a_key() {
    let fixture = database().await;
    let state = state_for(&config(&fixture.options.url, ""));
    let budget = FallbackBudget {
        state: Arc::downgrade(&state),
    };
    let keyless = request_of(NO_KEY);
    let hop = HopCheck {
        request: &keyless,
        caller: None,
    };
    assert!(budget.within_budget(FALLBACK_GROUP, &hop).await);
    assert_eq!(Arc::strong_count(&state), 1);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn budget_fails_closed_when_the_spend_reader_is_gone() {
    let fixture = database().await;
    let state = state_for(&config(&fixture.options.url, ""));
    *state
        .virtual_key_auth
        .central_ports
        .budget
        .lock()
        .expect("the budget cell locks") = None;
    let budget = FallbackBudget {
        state: Arc::downgrade(&state),
    };
    let body = request_of(NO_KEY);
    let spent = caller(SPENT_KEY);
    let hop = HopCheck {
        request: &body,
        caller: Some(&spent),
    };
    assert!(!budget.within_budget(FALLBACK_GROUP, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn caller_narrow_key_is_refused_though_the_body_names_a_wide_one() {
    let fixture = database().await;
    let state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_model_access: true\n",
    ));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let wide_body = request_of(WIDE_KEY);
    let wide = caller(WIDE_KEY);
    let narrow = caller(NARROW_KEY);
    let wide_hop = HopCheck {
        request: &wide_body,
        caller: Some(&wide),
    };
    let narrow_hop = HopCheck {
        request: &wide_body,
        caller: Some(&narrow),
    };
    assert!(access.authorized(FALLBACK_GROUP, &wide_hop).await);
    assert!(!access.authorized(FALLBACK_GROUP, &narrow_hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn caller_over_budget_is_not_lifted_by_a_body_key_with_budget_left() {
    let fixture = database().await;
    let state = state_for(&config(&fixture.options.url, ""));
    let budget = FallbackBudget {
        state: Arc::downgrade(&state),
    };
    let uncapped_body = request_of(UNCAPPED_KEY);
    let uncapped = caller(UNCAPPED_KEY);
    let spent = caller(SPENT_KEY);
    let uncapped_hop = HopCheck {
        request: &uncapped_body,
        caller: Some(&uncapped),
    };
    let spent_hop = HopCheck {
        request: &uncapped_body,
        caller: Some(&spent),
    };
    assert!(budget.within_budget(FALLBACK_GROUP, &uncapped_hop).await);
    assert!(!budget.within_budget(FALLBACK_GROUP, &spent_hop).await);
    fixture.close_async().await.expect("the fixture closes");
}

// a body naming a narrow or spent key in either metadata bucket checks nothing without an authenticated caller
#[rstest]
#[case::litellm_metadata(SECONDARY_KEY)]
#[case::narrow(NARROW_KEY)]
#[case::spent(SPENT_KEY)]
#[tokio::test]
async fn caller_absent_passes_both_checks_whatever_the_body_names(#[case] text: &str) {
    let fixture = database().await;
    let state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_model_access: true\n",
    ));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let budget = FallbackBudget {
        state: Arc::downgrade(&state),
    };
    let body = request_of(text);
    let hop = HopCheck {
        request: &body,
        caller: None,
    };
    assert!(access.authorized(FALLBACK_GROUP, &hop).await);
    assert!(budget.within_budget(FALLBACK_GROUP, &hop).await);
    assert_eq!(Arc::strong_count(&state), 1);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn dropped_state_answers_false_for_both_checks() {
    let fixture = database().await;
    let state = state_for(&config(&fixture.options.url, ""));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let budget = FallbackBudget {
        state: Arc::downgrade(&state),
    };
    let keyless = request_of(NO_KEY);
    let hop = HopCheck {
        request: &keyless,
        caller: None,
    };
    assert!(access.authorized(FALLBACK_GROUP, &hop).await);
    assert!(budget.within_budget(FALLBACK_GROUP, &hop).await);
    drop(state);
    assert!(!access.authorized(FALLBACK_GROUP, &hop).await);
    assert!(!budget.within_budget(FALLBACK_GROUP, &hop).await);
    fixture.close_async().await.expect("the fixture closes");
}
