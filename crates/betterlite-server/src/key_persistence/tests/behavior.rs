use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::auth_context_sources::sso::abbreviate_api_key;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::BudgetLimitEntry;
use chrono::DateTime;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::access_group_sync::fixtures::{ScriptedCache, ScriptedKeyDatabase};
use crate::key_access::error::DetailShape;
use crate::router_weight_references::error::RouterWeightError;

use super::super::Row;
use super::super::error::KeyPersistenceError;
use super::super::generation::{generate_key_helper_fn, prepare};
use super::super::input::{ArgsMap, GenerateKeyInput, RequestType};
use super::super::metadata::{MetadataLimits, metadata_json_with_limits};
use super::super::persist::{decorate, finish};
use super::super::settings::KeyPersistenceSettings;
use super::support::{
    BrokenNonces, CountingNonces, Ports, cipher, failing_cipher, fixture, json, map, object,
    settings, strings, text,
};

const TOKEN: &str = "sk-1234567890abcdef";

fn empty_limits() -> MetadataLimits<'static> {
    MetadataLimits {
        model_rpm_limit: None,
        model_tpm_limit: None,
        mcp_rpm_limit: None,
        tag_rpm_limit: None,
        guardrails: None,
        policies: None,
        prompts: None,
    }
}

fn random_token() -> String {
    format!("sk-{}", URL_SAFE_NO_PAD.encode([7_u8; 16]))
}

fn string_field<'row>(row: &'row Row, name: &str) -> &'row str {
    match row.get(name) {
        Some(JsonData::String(value)) => value.as_str(),
        other => panic!("{name} is a string, found {other:?}"),
    }
}

fn key_names(row: &Row) -> Vec<&str> {
    row.keys().map(String::as_str).collect()
}

#[tokio::test]
async fn no_db_before_generation() {
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let random = CountingNonces::default();
    let cipher = cipher();
    let input = GenerateKeyInput {
        token: Some("sk-never".to_owned()),
        ..GenerateKeyInput::default()
    };
    let state = fixture.state(None, &membership, &cache, &settings, &ports);
    let error = generate_key_helper_fn(&state, &input, &cipher, &random)
        .await
        .expect_err("a missing database");
    assert!(matches!(error, KeyPersistenceError::NoDatabase));
    assert_eq!(
        error.to_string(),
        "Connect Proxy to database to generate keys - https://docs.litellm.ai/docs/proxy/virtual_keys "
    );
    assert_eq!(error.response(), (None, None));
    assert_eq!(random.calls(), 0);
    assert!(membership.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn router_validation_before_randomness() {
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let settings = settings();
    let ports = Ports::default();
    let random = CountingNonces::default();
    let cipher = cipher();
    let store = PostgresStore { pool: None };

    let unresolved = GenerateKeyInput {
        router_settings: Some(object(r#"{"weights": {"gpt-4o": {"dep-1": 1}}}"#)),
        ..GenerateKeyInput::default()
    };
    let state = fixture.state(Some(&store), &membership, &cache, &settings, &ports);
    let error = generate_key_helper_fn(&state, &unresolved, &cipher, &random)
        .await
        .expect_err("no model repository");
    assert!(matches!(
        error,
        KeyPersistenceError::RouterWeights(RouterWeightError::DatabaseUnavailable)
    ));
    assert_eq!(error.response(), (Some(503_u16), Some(DetailShape::Text)));
    assert_eq!(random.calls(), 0);

    let invalid = GenerateKeyInput {
        router_settings: Some(object(r#"{"weights": {"gpt-4o": {"dep-1": 0}}}"#)),
        ..GenerateKeyInput::default()
    };
    let error = generate_key_helper_fn(&state, &invalid, &cipher, &random)
        .await
        .expect_err("a weight of zero");
    assert!(matches!(
        error,
        KeyPersistenceError::RouterWeights(RouterWeightError::InvalidSettings(_))
    ));
    assert_eq!(error.response(), (Some(400_u16), Some(DetailShape::Text)));
    assert_eq!(random.calls(), 0);
}

#[test]
fn token_key_random_precedence() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let clock = fixture.clock();
    let random = CountingNonces::default();

    let supplied = GenerateKeyInput {
        token: Some("sk-token".to_owned()),
        key: Some("sk-key".to_owned()),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&supplied, &cipher, clock, &random, &settings).expect("the supplied token");
    assert_eq!(prepared.token, "sk-token");
    assert_eq!(random.calls(), 0);

    let raw = GenerateKeyInput {
        key: Some("custom-key".to_owned()),
        ..GenerateKeyInput::default()
    };
    let prepared = prepare(&raw, &cipher, clock, &random, &settings).expect("the raw key");
    assert_eq!(prepared.token, "custom-key");
    assert_eq!(random.calls(), 0);

    let generated = prepare(
        &GenerateKeyInput::default(),
        &cipher,
        clock,
        &random,
        &settings,
    )
    .expect("the generated token");
    assert_eq!(generated.token, random_token());
    assert_eq!(generated.token.len(), 3 + 22);
    assert_eq!(random.calls(), 1);
    let decoded = URL_SAFE_NO_PAD
        .decode(generated.token.strip_prefix("sk-").expect("the prefix"))
        .expect("base64");
    assert_eq!(decoded, vec![7_u8; 16]);

    let short = KeyPersistenceSettings {
        generated_key_length: 8,
        ..settings.clone()
    };
    let generated = prepare(
        &GenerateKeyInput::default(),
        &cipher,
        clock,
        &random,
        &short,
    )
    .expect("the short token");
    assert_eq!(generated.token.len(), 3 + 11);
    let decoded = URL_SAFE_NO_PAD
        .decode(generated.token.strip_prefix("sk-").expect("the prefix"))
        .expect("base64");
    assert_eq!(decoded, vec![7_u8; 8]);
}

#[test]
fn generation_defaults_all_fields() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let prepared = prepare(
        &GenerateKeyInput::default(),
        &cipher,
        fixture.clock(),
        &random,
        &settings,
    )
    .expect("the default key");

    assert_eq!(
        key_names(&prepared.user_data),
        vec![
            "allowed_cache_controls",
            "budget_duration",
            "budget_reset_at",
            "max_budget",
            "max_parallel_requests",
            "metadata",
            "models",
            "object_permission_id",
            "organization_id",
            "rpm_limit",
            "spend",
            "sso_user_id",
            "team_id",
            "tpm_limit",
            "user_alias",
            "user_email",
            "user_id",
            "user_role",
        ]
    );
    assert_eq!(
        key_names(&prepared.key_data),
        vec![
            "access_group_ids",
            "agent_id",
            "aliases",
            "allowed_cache_controls",
            "allowed_routes",
            "blocked",
            "budget_duration",
            "budget_fallbacks",
            "budget_id",
            "budget_limits",
            "budget_reset_at",
            "config",
            "created_by",
            "expires",
            "key_alias",
            "key_type",
            "max_budget",
            "max_parallel_requests",
            "metadata",
            "model_max_budget",
            "models",
            "object_permission_id",
            "organization_id",
            "permissions",
            "project_id",
            "router_settings",
            "rpm_limit",
            "spend",
            "team_id",
            "token",
            "tpd_limit",
            "tpm_limit",
            "updated_by",
            "user_id",
        ]
    );

    for name in [
        "max_budget",
        "user_email",
        "user_id",
        "user_alias",
        "team_id",
        "organization_id",
        "user_role",
        "max_parallel_requests",
        "tpm_limit",
        "rpm_limit",
        "budget_duration",
        "budget_reset_at",
        "sso_user_id",
        "object_permission_id",
    ] {
        assert_eq!(
            prepared.user_data.get(name),
            Some(&JsonData::Null),
            "{name}"
        );
    }
    assert_eq!(prepared.user_data.get("spend"), Some(&json("0")));
    assert_eq!(
        prepared.user_data.get("models"),
        Some(&JsonData::Array(Vec::new()))
    );
    assert_eq!(prepared.user_data.get("metadata"), Some(&text("{}")));
    assert_eq!(
        prepared.user_data.get("allowed_cache_controls"),
        Some(&JsonData::Array(Vec::new()))
    );
    assert!(!prepared.user_data.contains_key("teams"));
    assert!(!prepared.user_data.contains_key("model_max_budget"));

    assert_eq!(prepared.key_data.get("token"), Some(&text(&random_token())));
    for name in [
        "key_alias",
        "expires",
        "user_id",
        "team_id",
        "agent_id",
        "project_id",
        "max_parallel_requests",
        "tpm_limit",
        "rpm_limit",
        "tpd_limit",
        "budget_duration",
        "budget_reset_at",
        "organization_id",
        "budget_id",
        "blocked",
        "budget_limits",
        "created_by",
        "updated_by",
        "key_type",
        "object_permission_id",
    ] {
        assert_eq!(prepared.key_data.get(name), Some(&JsonData::Null), "{name}");
    }
    assert_eq!(prepared.key_data.get("spend"), Some(&json("0")));
    assert_eq!(prepared.key_data.get("max_budget"), Some(&JsonData::Null));
    for name in [
        "aliases",
        "config",
        "permissions",
        "model_max_budget",
        "budget_fallbacks",
        "router_settings",
        "metadata",
    ] {
        assert_eq!(prepared.key_data.get(name), Some(&text("{}")), "{name}");
    }
    assert_eq!(
        prepared.key_data.get("allowed_routes"),
        Some(&JsonData::Array(Vec::new()))
    );
    assert_eq!(
        prepared.key_data.get("access_group_ids"),
        Some(&JsonData::Array(Vec::new()))
    );
}

#[test]
fn expiry_vs_reset_clock() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        duration: Some("1d".to_owned()),
        budget_duration: Some("1d".to_owned()),
        key_budget_duration: Some("2d".to_owned()),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&input, &cipher, fixture.clock(), &random, &settings).expect("the timed fields");
    assert_eq!(
        prepared.key_data.get("expires"),
        Some(&text("2026-05-02T10:00:00.123456Z"))
    );
    assert_eq!(
        prepared.user_data.get("budget_reset_at"),
        Some(&text("2026-05-02T00:00:00Z"))
    );
    assert_eq!(
        prepared.key_data.get("budget_reset_at"),
        Some(&text("2026-05-03T00:00:00Z"))
    );

    let expiry_only = GenerateKeyInput {
        duration: Some("1d".to_owned()),
        ..GenerateKeyInput::default()
    };
    let prepared = prepare(&expiry_only, &cipher, fixture.clock(), &random, &settings)
        .expect("the expiry only");
    assert_eq!(
        prepared.key_data.get("expires"),
        Some(&text("2026-05-02T10:00:00.123456Z"))
    );
    assert_eq!(
        prepared.key_data.get("budget_reset_at"),
        Some(&JsonData::Null)
    );
    assert_eq!(
        prepared.user_data.get("budget_reset_at"),
        Some(&JsonData::Null)
    );

    let reset_only = GenerateKeyInput {
        budget_duration: Some("1d".to_owned()),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&reset_only, &cipher, fixture.clock(), &random, &settings).expect("the reset only");
    assert_eq!(prepared.key_data.get("expires"), Some(&JsonData::Null));
    assert_eq!(
        prepared.user_data.get("budget_reset_at"),
        Some(&text("2026-05-02T00:00:00Z"))
    );
}

#[test]
fn window_reset_overwrites_copy() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let windows = vec![
        BudgetLimitEntry {
            budget_duration: "1d".to_owned(),
            max_budget: Decimal::from(10_i64),
            reset_at: Some(Timestamp::Aware(
                DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z").expect("a timestamp"),
            )),
        },
        BudgetLimitEntry {
            budget_duration: "2d".to_owned(),
            max_budget: Decimal::new(25, 1),
            reset_at: None,
        },
    ];
    let input = GenerateKeyInput {
        budget_limits: Some(windows),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&input, &cipher, fixture.clock(), &random, &settings).expect("the budget windows");
    let JsonData::Array(items) = json(string_field(&prepared.key_data, "budget_limits")) else {
        panic!("budget_limits decodes to a list");
    };
    assert_eq!(items.len(), 2);
    let Some(JsonData::Object(first)) = items.first() else {
        panic!("the first window is an object");
    };
    assert_eq!(first.get("budget_duration"), Some(&text("1d")));
    assert_eq!(first.get("max_budget"), Some(&json("10")));
    assert_eq!(
        first.get("reset_at"),
        Some(&text("2026-05-02T00:00:00+00:00"))
    );
    let Some(JsonData::Object(second)) = items.get(1) else {
        panic!("the second window is an object");
    };
    assert_eq!(second.get("budget_duration"), Some(&text("2d")));
    assert_eq!(second.get("max_budget"), Some(&json("2.5")));
    assert_eq!(
        second.get("reset_at"),
        Some(&text("2026-05-03T00:00:00+00:00"))
    );

    let empty = GenerateKeyInput {
        budget_limits: Some(Vec::new()),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&empty, &cipher, fixture.clock(), &random, &settings).expect("no windows");
    assert_eq!(
        prepared.key_data.get("budget_limits"),
        Some(&JsonData::Null)
    );
}

#[test]
fn metadata_null_vs_empty() {
    let cipher = cipher();
    let none = empty_limits();
    assert_eq!(
        metadata_json_with_limits(None, none, &cipher).expect("null metadata"),
        "null"
    );
    let empty_metadata = BTreeMap::new();
    assert_eq!(
        metadata_json_with_limits(Some(&empty_metadata), none, &cipher).expect("empty metadata"),
        "{}"
    );
    let guardrails: Vec<String> = Vec::new();
    let empty_guardrails = MetadataLimits {
        guardrails: Some(&guardrails),
        ..none
    };
    assert_eq!(
        metadata_json_with_limits(None, empty_guardrails, &cipher).expect("an empty override"),
        "{\"guardrails\":[]}"
    );
    let models = BTreeMap::new();
    let empty_models = MetadataLimits {
        model_rpm_limit: Some(&models),
        ..none
    };
    assert_eq!(
        metadata_json_with_limits(None, empty_models, &cipher).expect("an empty model map"),
        "{\"model_rpm_limit\":{}}"
    );
}

#[test]
fn seven_metadata_overrides() {
    let cipher = cipher();
    let rpm = object(r#"{"gpt-4o": 10}"#);
    let tpm = object(r#"{"gpt-4o": 100}"#);
    let mcp = BTreeMap::from([("server-1".to_owned(), 3_i64)]);
    let tag = BTreeMap::from([("fast".to_owned(), 7_i64)]);
    let guardrails = vec!["guard-1".to_owned()];
    let policies = vec!["policy-1".to_owned()];
    let prompts = vec!["prompt-1".to_owned()];
    let limits = MetadataLimits {
        model_rpm_limit: Some(&rpm),
        model_tpm_limit: Some(&tpm),
        mcp_rpm_limit: Some(&mcp),
        tag_rpm_limit: Some(&tag),
        guardrails: Some(&guardrails),
        policies: Some(&policies),
        prompts: Some(&prompts),
    };
    let metadata =
        object(r#"{"model_rpm_limit": {"old": 1}, "guardrails": ["old"], "team": "t1"}"#);
    let encoded =
        metadata_json_with_limits(Some(&metadata), limits, &cipher).expect("the overrides");
    let JsonData::Object(merged) = json(&encoded) else {
        panic!("the metadata is an object");
    };
    assert_eq!(
        merged.get("model_rpm_limit"),
        Some(&JsonData::Object(rpm.clone()))
    );
    assert_eq!(
        merged.get("model_tpm_limit"),
        Some(&JsonData::Object(tpm.clone()))
    );
    assert_eq!(
        merged.get("mcp_rpm_limit"),
        Some(&JsonData::Object(BTreeMap::from([(
            "server-1".to_owned(),
            json("3")
        )])))
    );
    assert_eq!(
        merged.get("tag_rpm_limit"),
        Some(&JsonData::Object(BTreeMap::from([(
            "fast".to_owned(),
            json("7")
        )])))
    );
    assert_eq!(merged.get("guardrails"), Some(&strings(&["guard-1"])));
    assert_eq!(merged.get("policies"), Some(&strings(&["policy-1"])));
    assert_eq!(merged.get("prompts"), Some(&strings(&["prompt-1"])));
    assert_eq!(merged.get("team"), Some(&text("t1")));
    assert_eq!(
        merged.keys().map(String::as_str).collect::<Vec<_>>(),
        vec![
            "guardrails",
            "mcp_rpm_limit",
            "model_rpm_limit",
            "model_tpm_limit",
            "policies",
            "prompts",
            "tag_rpm_limit",
            "team",
        ]
    );

    let cleared: Vec<String> = Vec::new();
    let empty_override = MetadataLimits {
        guardrails: Some(&cleared),
        ..empty_limits()
    };
    let metadata = object(r#"{"guardrails": ["old"]}"#);
    let encoded = metadata_json_with_limits(Some(&metadata), empty_override, &cipher)
        .expect("the empty override");
    assert_eq!(encoded, "{\"guardrails\":[]}");
}

#[test]
fn callbacks_encrypted_before_user_and_key() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        metadata: map(json(
            r#"{"logging": [{"callback_name": "custom", "callback_vars": {"api_key": "sk-callback", "endpoint": "https://example.test"}}], "callback_settings": {"callback_vars": {"api_key": "sk-settings"}}}"#,
        )),
        ..GenerateKeyInput::default()
    };
    let prepared = prepare(&input, &cipher, fixture.clock(), &random, &settings)
        .expect("the encrypted metadata");
    let user_metadata = string_field(&prepared.user_data, "metadata");
    let key_metadata = string_field(&prepared.key_data, "metadata");
    assert_eq!(user_metadata, key_metadata);
    assert!(!user_metadata.contains("sk-callback"));
    assert!(!user_metadata.contains("sk-settings"));

    let JsonData::Object(fields) = json(user_metadata) else {
        panic!("the metadata is an object");
    };
    let Some(JsonData::Array(logging)) = fields.get("logging") else {
        panic!("logging is a list");
    };
    let Some(JsonData::Object(entry)) = logging.first() else {
        panic!("the logging entry is an object");
    };
    let Some(JsonData::Object(vars)) = entry.get("callback_vars") else {
        panic!("the callback vars are an object");
    };
    let Some(JsonData::String(logging_secret)) = vars.get("api_key") else {
        panic!("the api key is a string");
    };
    assert!(logging_secret.starts_with("litellm_enc::"));
    assert_eq!(vars.get("endpoint"), Some(&text("https://example.test")));
    let Some(JsonData::Object(settings_slot)) = fields.get("callback_settings") else {
        panic!("callback_settings is an object");
    };
    let Some(JsonData::Object(settings_vars)) = settings_slot.get("callback_vars") else {
        panic!("the settings vars are an object");
    };
    let Some(JsonData::String(settings_secret)) = settings_vars.get("api_key") else {
        panic!("the settings api key is a string");
    };
    assert!(settings_secret.starts_with("litellm_enc::"));
    assert_ne!(logging_secret, settings_secret);
}

#[test]
fn callback_ciphertext_not_double_encrypted() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        metadata: map(json(
            r#"{"callback_settings": {"callback_vars": {"api_key": "litellm_enc::c2VhbGVk"}}}"#,
        )),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&input, &cipher, fixture.clock(), &random, &settings).expect("the sealed metadata");
    let stored = string_field(&prepared.key_data, "metadata");
    assert_eq!(stored.matches("litellm_enc::").count(), 1);
    assert!(stored.contains("litellm_enc::c2VhbGVk"));
}

#[test]
fn callback_encryption_failure_preserves_source_value() {
    let fixture = fixture();
    let cipher = failing_cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        metadata: map(json(
            r#"{"callback_settings": {"callback_vars": {"api_key": "sk-plain", "endpoint": "https://example.test"}}}"#,
        )),
        ..GenerateKeyInput::default()
    };
    let prepared = prepare(&input, &cipher, fixture.clock(), &random, &settings)
        .expect("the plaintext metadata");
    let stored = string_field(&prepared.key_data, "metadata");
    assert!(stored.contains("sk-plain"));
    assert!(!stored.contains("litellm_enc::"));
    assert!(stored.contains("https://example.test"));
}

#[test]
fn pretry_errors_unchanged() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();

    let broken_clock = GenerateKeyInput {
        duration: Some("sometimes".to_owned()),
        ..GenerateKeyInput::default()
    };
    let error = prepare(&broken_clock, &cipher, fixture.clock(), &random, &settings)
        .expect_err("an unknown duration");
    assert!(matches!(error, KeyPersistenceError::Clock(_)));
    assert_eq!(error.response(), (None, None));

    let broken_budget = GenerateKeyInput {
        model_max_budget: map(json(r#"{"gpt-4o": {"tpm_limit": 1.5}}"#)),
        ..GenerateKeyInput::default()
    };
    let error = prepare(&broken_budget, &cipher, fixture.clock(), &random, &settings)
        .expect_err("a fractional model limit");
    assert!(matches!(error, KeyPersistenceError::ModelBudget(_)));
    assert_eq!(error.response(), (None, None));

    let error = prepare(
        &GenerateKeyInput::default(),
        &cipher,
        fixture.clock(),
        &BrokenNonces,
        &settings,
    )
    .expect_err("no random bytes");
    assert!(matches!(error, KeyPersistenceError::Random(_)));
    assert_eq!(error.response(), (None, None));
}

#[test]
fn user_conditional_teams_and_model_budgets() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let prepared = prepare(
        &GenerateKeyInput::default(),
        &cipher,
        fixture.clock(),
        &random,
        &settings,
    )
    .expect("the default key");
    assert!(!prepared.user_data.contains_key("teams"));
    assert!(!prepared.user_data.contains_key("model_max_budget"));

    let with_teams = GenerateKeyInput {
        teams: Some(vec!["team-a".to_owned()]),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&with_teams, &cipher, fixture.clock(), &random, &settings).expect("the team list");
    assert_eq!(prepared.user_data.get("teams"), Some(&strings(&["team-a"])));

    let budgets = GenerateKeyInput {
        model_max_budget: map(json(r#"{"gpt-4o": {"max_budget": 12}}"#)),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&budgets, &cipher, fixture.clock(), &random, &settings).expect("the model budgets");
    assert_eq!(
        prepared.user_data.get("model_max_budget"),
        Some(&text("{\"gpt-4o\":{\"max_budget\":12}}"))
    );
    assert_eq!(
        prepared.key_data.get("model_max_budget"),
        Some(&text("{\"gpt-4o\":{\"max_budget\":12}}"))
    );

    let absent = GenerateKeyInput {
        model_max_budget: ArgsMap(None),
        ..GenerateKeyInput::default()
    };
    let prepared = prepare(&absent, &cipher, fixture.clock(), &random, &settings)
        .expect("the absent model budgets");
    assert!(!prepared.user_data.contains_key("model_max_budget"));
    assert_eq!(
        prepared.key_data.get("model_max_budget"),
        Some(&text("null"))
    );
}

#[test]
fn key_all_fields_and_unused_inputs() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        token: Some("sk-explicit".to_owned()),
        duration: Some("1d".to_owned()),
        models: vec!["m1".to_owned(), "m2".to_owned()],
        aliases: map(json(r#"{"a": 1}"#)),
        config: map(json(r#"{"b": true}"#)),
        spend: Decimal::new(125, 2),
        key_max_budget: Some(Decimal::from(5_i64)),
        key_budget_duration: Some("2d".to_owned()),
        budget_id: Some("budget-9".to_owned()),
        soft_budget: Some(Decimal::from(1_i64)),
        max_budget: Some(Decimal::from(10_i64)),
        blocked: Some(true),
        budget_duration: Some("1d".to_owned()),
        user_id: Some("u1".to_owned()),
        user_alias: Some("ua".to_owned()),
        team_id: Some("t1".to_owned()),
        agent_id: Some("agent-1".to_owned()),
        user_email: Some("u@example.test".to_owned()),
        user_role: Some("internal_user".to_owned()),
        max_parallel_requests: Some(7_i64),
        metadata: map(json(r#"{"team": "t1"}"#)),
        tpm_limit: Some(100_i64),
        rpm_limit: Some(200_i64),
        tpd_limit: Some(300_i64),
        key_alias: Some("alias-1".to_owned()),
        allowed_cache_controls: vec![text("no-cache")],
        permissions: map(json(r#"{"get_spend_routes": true}"#)),
        model_max_budget: map(json(r#"{"gpt-4o": {"max_budget": 12}}"#)),
        budget_fallbacks: Some(BTreeMap::from([(
            "gpt-4o".to_owned(),
            vec!["claude".to_owned()],
        )])),
        organization_id: Some("org-1".to_owned()),
        project_id: Some("project-1".to_owned()),
        teams: Some(vec!["team-a".to_owned()]),
        created_by: Some("admin".to_owned()),
        updated_by: Some("admin".to_owned()),
        allowed_routes: vec!["/chat".to_owned()],
        key_type: Some("default".to_owned()),
        sso_user_id: Some("sso-1".to_owned()),
        object_permission_id: Some("op-1".to_owned()),
        object_permission: Some(object(r#"{"mcp_servers": ["mcp-1"]}"#)),
        send_invite_email: Some(true),
        auto_rotate: Some(false),
        rotation_interval: Some("30d".to_owned()),
        router_settings: Some(object(r#"{"num_retries": 2}"#)),
        access_group_ids: Some(vec!["g1".to_owned(), "g2".to_owned()]),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&input, &cipher, fixture.clock(), &random, &settings).expect("the full key");

    let expected_user = [
        ("max_budget", json("10")),
        ("user_email", text("u@example.test")),
        ("user_id", text("u1")),
        ("user_alias", text("ua")),
        ("team_id", text("t1")),
        ("organization_id", text("org-1")),
        ("user_role", text("internal_user")),
        ("spend", json("1.25")),
        ("models", strings(&["m1", "m2"])),
        ("metadata", text("{\"team\":\"t1\"}")),
        ("max_parallel_requests", json("7")),
        ("tpm_limit", json("100")),
        ("rpm_limit", json("200")),
        ("budget_duration", text("1d")),
        ("budget_reset_at", text("2026-05-02T00:00:00Z")),
        ("allowed_cache_controls", strings(&["no-cache"])),
        ("sso_user_id", text("sso-1")),
        ("object_permission_id", text("op-1")),
        ("teams", strings(&["team-a"])),
        ("model_max_budget", text("{\"gpt-4o\":{\"max_budget\":12}}")),
    ];
    for (name, value) in expected_user {
        assert_eq!(prepared.user_data.get(name), Some(&value), "user {name}");
    }

    let expected_key = [
        ("token", text("sk-explicit")),
        ("key_alias", text("alias-1")),
        ("expires", text("2026-05-02T10:00:00.123456Z")),
        ("models", strings(&["m1", "m2"])),
        ("aliases", text("{\"a\":1}")),
        ("config", text("{\"b\":true}")),
        ("spend", json("1.25")),
        ("max_budget", json("5")),
        ("user_id", text("u1")),
        ("team_id", text("t1")),
        ("agent_id", text("agent-1")),
        ("project_id", text("project-1")),
        ("max_parallel_requests", json("7")),
        ("metadata", text("{\"team\":\"t1\"}")),
        ("tpm_limit", json("100")),
        ("rpm_limit", json("200")),
        ("tpd_limit", json("300")),
        ("budget_duration", text("2d")),
        ("budget_reset_at", text("2026-05-03T00:00:00Z")),
        ("allowed_cache_controls", strings(&["no-cache"])),
        ("permissions", text("{\"get_spend_routes\":true}")),
        ("model_max_budget", text("{\"gpt-4o\":{\"max_budget\":12}}")),
        ("budget_fallbacks", text("{\"gpt-4o\":[\"claude\"]}")),
        ("organization_id", text("org-1")),
        ("budget_id", text("budget-9")),
        ("blocked", JsonData::Bool(true)),
        ("budget_limits", JsonData::Null),
        ("created_by", text("admin")),
        ("updated_by", text("admin")),
        ("allowed_routes", strings(&["/chat"])),
        ("key_type", text("default")),
        ("object_permission_id", text("op-1")),
        ("router_settings", text("{\"num_retries\":2}")),
        ("access_group_ids", strings(&["g1", "g2"])),
    ];
    for (name, value) in expected_key {
        assert_eq!(prepared.key_data.get(name), Some(&value), "key {name}");
    }
    for unused in [
        "soft_budget",
        "object_permission",
        "send_invite_email",
        "key_name",
        "auto_rotate",
        "rotation_interval",
        "key_rotation_at",
    ] {
        assert!(!prepared.key_data.contains_key(unused), "{unused}");
    }
    assert!(!prepared.user_data.contains_key("object_permission"));
    assert!(!prepared.user_data.contains_key("soft_budget"));
}

#[test]
fn disable_name_literal_true() {
    let fixture = fixture();
    let membership = ScriptedKeyDatabase::new(BTreeMap::new());
    let cache = ScriptedCache::new();
    let ports = Ports::default();
    let input = GenerateKeyInput {
        token: Some(TOKEN.to_owned()),
        ..GenerateKeyInput::default()
    };

    let mut disabled = settings();
    disabled.disable_key_name = true;
    let state = fixture.state(None, &membership, &cache, &disabled, &ports);
    let mut row = Row::new();
    decorate(&state, &input, TOKEN, &mut row).expect("no rotation");
    assert!(!row.contains_key("key_name"));

    let enabled = settings();
    let state = fixture.state(None, &membership, &cache, &enabled, &ports);
    let mut row = Row::new();
    decorate(&state, &input, TOKEN, &mut row).expect("no rotation");
    let expected = abbreviate_api_key(
        &SecretString::from(TOKEN.to_owned()),
        enabled.minimum_custom_key_length,
    );
    assert_eq!(row.get("key_name"), Some(&text(&expected)));
    assert_eq!(expected, "sk-...cdef");
}

#[test]
fn router_response_yaml_fallback() {
    let input = GenerateKeyInput {
        budget_id: Some("budget-1".to_owned()),
        ..GenerateKeyInput::default()
    };
    let mut stored = Row::new();
    stored.insert(
        "router_settings".to_owned(),
        text("{\"weights\": {\"gpt-4o\": {\"dep-1\": 1}}}"),
    );
    stored.insert("budget_id".to_owned(), text("stale"));
    let finished = finish(stored, Row::new(), &input);
    assert_eq!(
        finished.get("router_settings"),
        Some(&json(r#"{"weights": {"gpt-4o": {"dep-1": 1}}}"#))
    );
    assert_eq!(finished.get("budget_id"), Some(&text("budget-1")));

    let mut invalid = Row::new();
    invalid.insert("router_settings".to_owned(), text("not: [valid"));
    let finished = finish(invalid, Row::new(), &input);
    assert_eq!(
        finished.get("router_settings"),
        Some(&JsonData::Object(BTreeMap::new()))
    );

    let mut null = Row::new();
    null.insert("router_settings".to_owned(), JsonData::Null);
    let finished = finish(null, Row::new(), &input);
    assert_eq!(finished.get("router_settings"), Some(&JsonData::Null));

    let finished = finish(Row::new(), Row::new(), &input);
    assert_eq!(finished.get("router_settings"), Some(&JsonData::Null));

    let none = GenerateKeyInput::default();
    let finished = finish(Row::new(), Row::new(), &none);
    assert_eq!(finished.get("budget_id"), Some(&JsonData::Null));
}

#[test]
fn user_overlay_changes_key_budget() {
    let fixture = fixture();
    let cipher = cipher();
    let settings = settings();
    let random = CountingNonces::default();
    let input = GenerateKeyInput {
        request_type: RequestType::User,
        token: Some("sk-overlay".to_owned()),
        key_max_budget: Some(Decimal::from(10_i64)),
        max_budget: Some(Decimal::from(20_i64)),
        duration: Some("1d".to_owned()),
        user_email: Some("overlay@example.test".to_owned()),
        ..GenerateKeyInput::default()
    };
    let prepared =
        prepare(&input, &cipher, fixture.clock(), &random, &settings).expect("the overlaid key");
    assert_eq!(prepared.key_data.get("max_budget"), Some(&json("10")));
    let finished = finish(prepared.key_data, prepared.user_data, &input);
    assert_eq!(finished.get("max_budget"), Some(&json("20")));
    assert_eq!(
        finished.get("budget_reset_at"),
        Some(&text("2026-05-02T00:00:00Z"))
    );
    assert_eq!(
        finished.get("user_email"),
        Some(&text("overlay@example.test"))
    );
    assert_eq!(finished.get("token"), Some(&text("sk-overlay")));

    let key_request = GenerateKeyInput {
        request_type: RequestType::Key,
        ..input.clone()
    };
    let prepared =
        prepare(&key_request, &cipher, fixture.clock(), &random, &settings).expect("the key only");
    let finished = finish(prepared.key_data, prepared.user_data, &key_request);
    assert_eq!(finished.get("max_budget"), Some(&json("10")));
    assert!(!finished.contains_key("user_email"));
}
