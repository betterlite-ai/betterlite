#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_router::fallback_attempts::hops::{
    FallbackAccessCheck as _, FallbackBudgetCheck as _,
};
use betterlite_router::router_predicates::JsonMap;
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};

use super::{FallbackAccess, FallbackBudget, request_data};
use crate::routes::tests::state_for;

const NARROW_KEY: &str =
    r#"{"metadata":{"user_api_key_auth":{"token":"sk-narrow","models":["gpt-4o"]}}}"#;
const PROVIDER_KEY: &str =
    r#"{"metadata":{"user_api_key_auth":{"token":"sk-provider","models":["openai/*"]}}}"#;
const SECONDARY_KEY: &str = r#"{"metadata":{},"litellm_metadata":{"user_api_key_auth":{"token":"sk-secondary","spend":100.0,"max_budget":50.0,"models":["gpt-4o"]}}}"#;
const SPENT_KEY: &str =
    r#"{"metadata":{"user_api_key_auth":{"token":"sk-spent","spend":100.0,"max_budget":50.0}}}"#;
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
    let narrow = request_of(NARROW_KEY);
    assert!(access.authorized(ALLOWED_MODEL, &narrow).await);
    assert!(!access.authorized(FALLBACK_GROUP, &narrow).await);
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
    let narrow = request_of(NARROW_KEY);
    assert!(access.authorized(FALLBACK_GROUP, &narrow).await);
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
    let narrow = request_of(NARROW_KEY);
    assert!(access.authorized(FALLBACK_GROUP, &narrow).await);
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
    let provider = request_of(PROVIDER_KEY);
    assert!(access.authorized(ALLOWED_MODEL, &provider).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn access_flag_is_read_on_every_call() {
    let fixture = database().await;
    let mut state = state_for(&config(&fixture.options.url, ""));
    let access = FallbackAccess {
        state: Arc::downgrade(&state),
    };
    let narrow = request_of(NARROW_KEY);
    assert!(access.authorized(FALLBACK_GROUP, &narrow).await);
    Arc::get_mut(&mut state)
        .expect("the disabled check keeps no strong state")
        .auth_model_grants
        .enforce_fallback_model_access = true;
    assert!(!access.authorized(FALLBACK_GROUP, &narrow).await);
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
    assert!(access.authorized(FALLBACK_GROUP, &keyless).await);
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
    let spent = request_of(SPENT_KEY);
    assert!(!budget.within_budget(FALLBACK_GROUP, &spent).await);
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
    let spent = request_of(SPENT_KEY);
    assert!(budget.within_budget(FALLBACK_GROUP, &spent).await);
    assert_eq!(Arc::strong_count(&state), 1);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn budget_flag_is_read_on_every_call() {
    let fixture = database().await;
    let mut state = state_for(&config(
        &fixture.options.url,
        "  enforce_fallback_budget: false\n",
    ));
    let budget = FallbackBudget {
        state: Arc::downgrade(&state),
    };
    let spent = request_of(SPENT_KEY);
    assert!(budget.within_budget(FALLBACK_GROUP, &spent).await);
    Arc::get_mut(&mut state)
        .expect("the disabled check keeps no strong state")
        .config
        .document
        .general_settings
        .insert(
            "enforce_fallback_budget".to_owned(),
            ConfigValue::Bool(true),
        );
    assert!(!budget.within_budget(FALLBACK_GROUP, &spent).await);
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
    assert!(budget.within_budget(FALLBACK_GROUP, &keyless).await);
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
    let spent = request_of(SPENT_KEY);
    assert!(!budget.within_budget(FALLBACK_GROUP, &spent).await);
    fixture.close_async().await.expect("the fixture closes");
}

#[tokio::test]
async fn checks_find_the_token_in_litellm_metadata() {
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
    let request = request_of(SECONDARY_KEY);
    assert!(access.authorized(ALLOWED_MODEL, &request).await);
    assert!(!access.authorized(FALLBACK_GROUP, &request).await);
    assert!(!budget.within_budget(FALLBACK_GROUP, &request).await);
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
    assert!(access.authorized(FALLBACK_GROUP, &keyless).await);
    assert!(budget.within_budget(FALLBACK_GROUP, &keyless).await);
    drop(state);
    assert!(!access.authorized(FALLBACK_GROUP, &keyless).await);
    assert!(!budget.within_budget(FALLBACK_GROUP, &keyless).await);
    fixture.close_async().await.expect("the fixture closes");
}

// every JSON shape survives the hop's insertion-ordered map into the auth services' sorted one
#[test]
fn request_data_mirrors_the_hop_fields() {
    let text = r#"{"metadata":{"user_api_key_auth":{"token":"sk"}},"stream":true,"n":2,"stop":null,"tags":["a",1]}"#;
    let request = request_of(text);
    let expected: BTreeMap<String, JsonData> =
        serde_json::from_str(text).expect("the mirror parses");
    assert_eq!(request_data(&request), expected);
}
