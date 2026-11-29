use std::collections::BTreeMap;

use betterlite_auth::auth_context_sources::sso::abbreviate_api_key;
use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::access_group_sync::fixtures::{ScriptedCache, ScriptedKeyDatabase};

use super::super::Row;
use super::super::error::KeyPersistenceError;
use super::super::generation::prepare;
use super::super::input::{ArgsMap, GenerateKeyInput, RequestType};
use super::super::persist::{decorate, finish};
use super::super::saved_token::saved_token;
use super::support::{
    BrokenNonces, CountingNonces, Ports, cipher, failing_cipher, fixture, json, map, object,
    settings, strings, text,
};
use super::{TOKEN, string_field};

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

    let mut saved_row = Row::new();
    saved_row.insert("router_settings".to_owned(), text("not: [valid"));
    let saved = saved_token(&saved_row).expect("the saved settings fall back");
    assert_eq!(saved.router_settings, JsonData::Object(BTreeMap::new()));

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
