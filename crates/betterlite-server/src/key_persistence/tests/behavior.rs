use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::BudgetLimitEntry;
use chrono::DateTime;
use rust_decimal::Decimal;

use crate::access_group_sync::fixtures::{ScriptedCache, ScriptedKeyDatabase};
use crate::key_access::error::DetailShape;
use crate::router_weight_references::error::RouterWeightError;

use super::super::Row;
use super::super::error::KeyPersistenceError;
use super::super::generation::{generate_key_helper_fn, prepare};
use super::super::input::GenerateKeyInput;
use super::super::metadata::{MetadataLimits, metadata_json_with_limits};
use super::super::settings::KeyPersistenceSettings;
use super::support::{
    CountingNonces, Ports, cipher, empty_input, fixture, json, map, object, settings, strings, text,
};

mod payload;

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
        ..empty_input()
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
        ..empty_input()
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
        ..empty_input()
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
        ..empty_input()
    };
    let prepared =
        prepare(&supplied, &cipher, clock, &random, &settings).expect("the supplied token");
    assert_eq!(prepared.token, "sk-token");
    assert_eq!(random.calls(), 0);

    let raw = GenerateKeyInput {
        key: Some("custom-key".to_owned()),
        ..empty_input()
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

    assert_eq!(prepared.user_data.get("max_budget"), Some(&JsonData::Null));
    assert_eq!(prepared.user_data.get("user_email"), Some(&JsonData::Null));
    assert_eq!(prepared.user_data.get("user_id"), Some(&JsonData::Null));
    assert_eq!(prepared.user_data.get("user_alias"), Some(&JsonData::Null));
    assert_eq!(prepared.user_data.get("team_id"), Some(&JsonData::Null));
    assert_eq!(
        prepared.user_data.get("organization_id"),
        Some(&JsonData::Null)
    );
    assert_eq!(prepared.user_data.get("user_role"), Some(&JsonData::Null));
    assert_eq!(
        prepared.user_data.get("max_parallel_requests"),
        Some(&JsonData::Null)
    );
    assert_eq!(prepared.user_data.get("tpm_limit"), Some(&JsonData::Null));
    assert_eq!(prepared.user_data.get("rpm_limit"), Some(&JsonData::Null));
    assert_eq!(
        prepared.user_data.get("budget_duration"),
        Some(&JsonData::Null)
    );
    assert_eq!(
        prepared.user_data.get("budget_reset_at"),
        Some(&JsonData::Null)
    );
    assert_eq!(prepared.user_data.get("sso_user_id"), Some(&JsonData::Null));
    assert_eq!(
        prepared.user_data.get("object_permission_id"),
        Some(&JsonData::Null)
    );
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
    assert_eq!(prepared.key_data.get("key_alias"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("expires"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("user_id"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("team_id"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("agent_id"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("project_id"), Some(&JsonData::Null));
    assert_eq!(
        prepared.key_data.get("max_parallel_requests"),
        Some(&JsonData::Null)
    );
    assert_eq!(prepared.key_data.get("tpm_limit"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("rpm_limit"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("tpd_limit"), Some(&JsonData::Null));
    assert_eq!(
        prepared.key_data.get("budget_duration"),
        Some(&JsonData::Null)
    );
    assert_eq!(
        prepared.key_data.get("budget_reset_at"),
        Some(&JsonData::Null)
    );
    assert_eq!(
        prepared.key_data.get("organization_id"),
        Some(&JsonData::Null)
    );
    assert_eq!(prepared.key_data.get("budget_id"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("blocked"), Some(&JsonData::Null));
    assert_eq!(
        prepared.key_data.get("budget_limits"),
        Some(&JsonData::Null)
    );
    assert_eq!(prepared.key_data.get("created_by"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("updated_by"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("key_type"), Some(&JsonData::Null));
    assert_eq!(
        prepared.key_data.get("object_permission_id"),
        Some(&JsonData::Null)
    );
    assert_eq!(prepared.key_data.get("spend"), Some(&json("0")));
    assert_eq!(prepared.key_data.get("max_budget"), Some(&JsonData::Null));
    assert_eq!(prepared.key_data.get("aliases"), Some(&text("{}")));
    assert_eq!(prepared.key_data.get("config"), Some(&text("{}")));
    assert_eq!(prepared.key_data.get("permissions"), Some(&text("{}")));
    assert_eq!(prepared.key_data.get("model_max_budget"), Some(&text("{}")));
    assert_eq!(prepared.key_data.get("budget_fallbacks"), Some(&text("{}")));
    assert_eq!(prepared.key_data.get("router_settings"), Some(&text("{}")));
    assert_eq!(prepared.key_data.get("metadata"), Some(&text("{}")));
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
        ..empty_input()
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
        ..empty_input()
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
        ..empty_input()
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
        ..empty_input()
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
        ..empty_input()
    };
    let prepared =
        prepare(&empty, &cipher, fixture.clock(), &random, &settings).expect("no windows");
    assert_eq!(
        prepared.key_data.get("budget_limits"),
        Some(&JsonData::Null)
    );
}

#[test]
fn from_config_reads_every_section() {
    let lookup = BTreeMap::from([
        ("DISABLE_KEY_NAME".to_owned(), "true".to_owned()),
        (
            "LENGTH_OF_LITELLM_GENERATED_KEY".to_owned(),
            "24".to_owned(),
        ),
    ]);
    let config = ConfigLoader { lookup }
        .load("")
        .expect("the pinned sections load");
    let settings = KeyPersistenceSettings::from_config(&config);
    assert!(settings.disable_key_name);
    assert_eq!(settings.generated_key_length, 24);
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
    let mcp = BTreeMap::new();
    let empty_mcp = MetadataLimits {
        mcp_rpm_limit: Some(&mcp),
        ..none
    };
    assert_eq!(
        metadata_json_with_limits(None, empty_mcp, &cipher).expect("an empty mcp map"),
        "{\"mcp_rpm_limit\":{}}"
    );
    let policies: Vec<String> = Vec::new();
    let empty_policies = MetadataLimits {
        policies: Some(&policies),
        ..none
    };
    assert_eq!(
        metadata_json_with_limits(None, empty_policies, &cipher).expect("an empty policy list"),
        "{\"policies\":[]}"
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
