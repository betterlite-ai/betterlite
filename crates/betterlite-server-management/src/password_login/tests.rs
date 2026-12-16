#![cfg(test)]

use betterlite_db::budget_permission_rows::{JsonData, Timestamp};

use super::credentials::{get_ui_credentials, matches_credentials};
use betterlite_config::sections::password_login::Settings;
use chrono::{DateTime, TimeDelta, TimeZone as _, Utc};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};

#[rstest]
#[case::absent(None, "master")]
#[case::empty(Some(""), "")]
#[case::configured(Some("custom"), "custom")]
fn ui_credential_absent_vs_empty(#[case] password: Option<&str>, #[case] expected: &str) {
    let mut settings = Settings {
        password: password.map(SecretString::from),
        username: "admin".to_owned(),
        admin_id: "default_user_id".to_owned(),
        experimental: None,
        database_configured: false,
        budget: Some(Decimal::ONE),
        auth_header: Some("Authorization".to_owned()),
    };
    let master = SecretString::from("master");
    let (name, secret) = get_ui_credentials(&settings, Some(&master)).unwrap();
    assert_eq!(name, "admin");
    assert_eq!(secret.expose_secret(), expected);
    settings.password = None;
    assert_eq!(
        get_ui_credentials(&settings, None)
            .unwrap_err()
            .param
            .as_deref(),
        Some("UI_PASSWORD")
    );
}

#[rstest]
#[case::exact("\u{c4}lice", "p\u{e4}ss", true)]
#[case::case("\u{e4}lice", "p\u{e4}ss", false)]
#[case::space("\u{c4}lice ", "p\u{e4}ss", false)]
#[case::password("\u{c4}lice", "pass", false)]
#[case::normalization("A\u{308}lice", "p\u{e4}ss", false)]
fn ui_exact_unicode_comparison(#[case] name: &str, #[case] password: &str, #[case] expected: bool) {
    let settings = Settings {
        username: "\u{c4}lice".to_owned(),
        password: Some(SecretString::from("p\u{e4}ss")),
        admin_id: "default_user_id".to_owned(),
        experimental: None,
        database_configured: false,
        budget: Some(Decimal::ONE),
        auth_header: Some("Authorization".to_owned()),
    };
    assert_eq!(
        matches_credentials(&settings, None, name, &SecretString::from(password)).unwrap(),
        expected
    );
}

#[rstest]
#[case::never(None, true)]
#[case::just_before(Some(86399), false)]
#[case::boundary(Some(86400), true)]
#[case::after(Some(86401), true)]
#[case::future(Some(-1), false)]
#[tokio::test]
async fn breach_due_boundary(#[case] elapsed: Option<i64>, #[case] expected: bool) {
    let mut input = database_user();
    input.config = "{}".to_owned();
    input.now = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
    input.row.as_mut().unwrap().last_breach_check_at = elapsed.map(|seconds| {
        Timestamp::Aware(
            input
                .now
                .checked_sub_signed(TimeDelta::seconds(seconds))
                .unwrap()
                .fixed_offset(),
        )
    });
    let outcome = run(&input).await.unwrap();
    assert!(outcome.error.is_none());
    assert_eq!(
        outcome
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Screen)),
        expected
    );
}

use super::LoginResult;
use super::fixtures::Effect;
use super::fixtures::scenario::{DatabaseState, GateState, Outcome, Scenario, run};
use super::ports::SessionRequest;
use super::projection::create_ui_token_object;
use betterlite_auth::sso_types::identity::LoginMethod;
use betterlite_config::sections::Sections;
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use serde_json::Number;
use std::collections::BTreeMap;

#[rstest]
#[case::sso_complete_gate(
    (true, true, false, false),
    "403",
    "disable_password_login_when_sso_enabled"
)]
#[case::master_missing_even_with_ui_password((false, false, false, false), "500", "master_key")]
#[case::blocked_admin_before_password((false, false, true, true), "429", "username")]
#[tokio::test]
async fn gate_order(
    #[case] flags: (bool, bool, bool, bool),
    #[case] status: &str,
    #[case] param: &str,
) {
    let (block_sso, ready, master, blocked) = flags;
    let mut input = Scenario {
        config: format!(
            "general_settings: {{disable_password_login_when_sso_enabled: {block_sso}}}"
        ),
        env: BTreeMap::from([("DATABASE_URL".to_owned(), String::new())]),
        username: "admin".to_owned(),
        password: SecretString::from("master"),
        master: Some(SecretString::from("master")),
        row: None,
        gates: GateState {
            sso_ready: false,
            blocked: false,
        },
        database: DatabaseState {
            db_client: true,
            global_db: true,
        },
        now: DateTime::UNIX_EPOCH,
        breached: false,
        failure: None,
        previous_failure: true,
    };
    input.gates.sso_ready = ready;
    if !master {
        input.master = None;
    }
    input.gates.blocked = blocked;
    input
        .env
        .insert("UI_PASSWORD".to_owned(), "master".to_owned());
    let outcome = run(&input).await.unwrap();
    let error = outcome.error.unwrap();
    assert_eq!(
        (error.status.as_str(), error.param.as_deref()),
        (status, Some(param))
    );
    assert_eq!(error.error_type, "auth_error");
    assert_eq!(error.code, status);
    assert!(outcome.effects.is_empty());
    assert!(outcome.failed_counter);
}

#[rstest]
#[case::sso_incomplete_keeps_password(
    "general_settings: {disable_password_login_when_sso_enabled: true}",
    false
)]
#[case::env_disable_exact_bool("general_settings: {disable_env_credential_login: 'true'}", true)]
#[case::experimental_disabled_default("{}", true)]
#[case::admin_return_id_vs_key_owner("{}", false)]
#[tokio::test]
async fn admin_key_arguments(#[case] config: &str, #[case] ready: bool) {
    let mut input = Scenario {
        config: config.to_owned(),
        env: BTreeMap::from([("DATABASE_URL".to_owned(), String::new())]),
        username: "admin".to_owned(),
        password: SecretString::from("master"),
        master: Some(SecretString::from("master")),
        row: None,
        gates: GateState {
            sso_ready: false,
            blocked: false,
        },
        database: DatabaseState {
            db_client: true,
            global_db: true,
        },
        now: DateTime::UNIX_EPOCH,
        breached: false,
        failure: None,
        previous_failure: true,
    };
    input.gates.sso_ready = ready;
    input
        .env
        .insert("PROXY_ADMIN_ID".to_owned(), "owner".to_owned());
    input
        .env
        .insert("LITELLM_UI_SESSION_DURATION".to_owned(), "7h".to_owned());
    let outcome = run(&input).await.unwrap();
    assert!(outcome.error.is_none());
    let result = outcome.result.unwrap();
    assert_eq!(result.user_id, "default_user_id");
    assert_eq!(result.user_role.as_deref(), Some("proxy_admin"));
    assert!(result.user_email.is_none());
    assert!(!result.password_reset_required);
    assert_eq!(result.key.expose_secret(), "sk-fixture");
    assert!(!outcome.failed_counter);
    assert_eq!(
        outcome.effects.iter().map(Effect::name).collect::<Vec<_>>(),
        ["email", "admin", "key"]
    );
    let Effect::Admin { user_id } = &outcome.effects[1] else {
        panic!("admin write missing")
    };
    assert_eq!(user_id, "owner");
    let Effect::Key { request } = outcome.effects.last().unwrap() else {
        panic!("key missing")
    };
    assert_admin_request(request);
}

fn assert_admin_request(request: &SessionRequest) {
    assert_eq!(request.user_id, "owner");
    assert_eq!(request.user_role.as_deref(), Some("proxy_admin"));
    assert_eq!(request.duration, "7h");
    assert_eq!(request.team_id, "litellm-dashboard");
    assert_eq!(request.key_max_budget, Some(Decimal::ONE));
    assert_eq!(request.spend, Decimal::ZERO);
    let JsonData::Object(fields) =
        serde_json::from_str(&serde_json::to_string(request).unwrap()).unwrap()
    else {
        panic!("expected a session request object")
    };
    assert_eq!(
        fields.get("spend"),
        Some(&JsonData::Number(Number::from(0_i64)))
    );
    assert!(request.metadata.is_none());
    assert!(request.allowed_routes.is_none());
    assert!(request.llm_router.is_none());
    assert_eq!(
        serde_json::to_string(&request.request_type).unwrap(),
        "\"key\""
    );
    assert!(request.models.is_empty());
    assert!(request.aliases.is_empty());
    assert!(request.config.is_empty());
}

#[rstest]
#[case::env_admin_still_queries_email(Some("email"), true, vec!["email"])]
#[case::admin_user_write_before_database_check(None, false, vec!["email", "admin"])]
#[case::session_failure_does_not_clear_attempt(Some("key"), true, vec!["email", "admin", "key"])]
#[case::admin_write_failure(Some("admin"), true, vec!["email", "admin"])]
#[tokio::test]
async fn admin_failure_order(
    #[case] failure: Option<&str>,
    #[case] database: bool,
    #[case] effects: Vec<&str>,
) {
    let mut input = Scenario {
        failure: failure.map(str::to_owned),
        config: "general_settings: {password_policy_check_breached_passwords: false}".to_owned(),
        env: BTreeMap::from([("DATABASE_URL".to_owned(), String::new())]),
        username: "admin".to_owned(),
        password: SecretString::from("master"),
        master: Some(SecretString::from("master")),
        row: None,
        gates: GateState {
            sso_ready: false,
            blocked: false,
        },
        database: DatabaseState {
            db_client: true,
            global_db: true,
        },
        now: DateTime::UNIX_EPOCH,
        breached: false,
        previous_failure: true,
    };
    if !database {
        input.env.remove("DATABASE_URL");
    }
    let outcome = run(&input).await.unwrap();
    assert!(outcome.result.is_none());
    assert_eq!(outcome.error.unwrap().status, "500");
    assert!(outcome.failed_counter);
    assert_eq!(
        outcome.effects.iter().map(Effect::name).collect::<Vec<_>>(),
        effects
    );
}

fn database_user() -> Scenario {
    Scenario {
        username: "alice@example.com".to_owned(),
        password: SecretString::from("Tr0ub4dor&3-horse"),
        row: Some(serde_json::from_str::<LiteLLMUserTable>(r#"{"user_id":"alice","user_email":"alice@example.com","user_role":"internal_user","password":"ed959ca4a127cf7607afafe90c900b004d51ae2e40be4d1419114915a1f3db01"}"#).unwrap()),
        config: "general_settings: {password_policy_check_breached_passwords: false}".to_owned(),
        env: BTreeMap::from([("DATABASE_URL".to_owned(), String::new())]),
        master: Some(SecretString::from("master")),
        gates: GateState { sso_ready: false, blocked: false },
        database: DatabaseState { db_client: true, global_db: true },
        now: DateTime::UNIX_EPOCH,
        breached: false,
        failure: None,
        previous_failure: true,
    }
}

#[rstest]
#[case::unknown_and_wrong_same_error((false, true, true), "invalid_credentials")]
#[case::wrong_password((true, true, true), "invalid_credentials")]
#[case::no_password_not_counted((true, false, false), "password")]
#[tokio::test]
async fn rejected_user(#[case] flags: (bool, bool, bool), #[case] param: &str) {
    let (exists, password, counted) = flags;
    let mut input = database_user();
    input.previous_failure = false;
    input.password = SecretString::from("wrong");
    if !exists {
        input.row = None;
    }
    if !password {
        input.row.as_mut().unwrap().password = None;
    }
    let outcome = run(&input).await.unwrap();
    let error = outcome.error.unwrap();
    assert_eq!(error.status, "401");
    assert_eq!(error.param.as_deref(), Some(param));
    assert_eq!(outcome.failed_counter, counted);
    assert_eq!(
        outcome.effects.iter().map(Effect::name).collect::<Vec<_>>(),
        ["email"]
    );
}

#[rstest]
#[case::database_session_arguments((false, false, true, true), None, vec!["email", "rehash", "screen", "stamp", "key"])]
#[case::reset_required_allowed_routes((true, false, true, true), None, vec!["email", "rehash", "screen", "stamp", "key"])]
#[case::breach_clean_does_not_clear_flag((false, true, true, true), None, vec!["email", "rehash", "screen", "stamp", "key"])]
#[case::breach_stamp_warning((true, false, true, true), Some("stamp"), vec!["email", "rehash", "screen", "stamp", "key"])]
#[case::rehash_write_failure_stops_login((false, false, true, false), Some("rehash"), vec!["email", "rehash"])]
#[case::password_writes_before_missing_database((false, false, false, false), None, vec!["email", "rehash", "screen", "stamp"])]
#[tokio::test]
async fn password_writes(
    #[case] flags: (bool, bool, bool, bool),
    #[case] failure: Option<&str>,
    #[case] effects: Vec<&str>,
) {
    let (breached, flagged, database, succeeds) = flags;
    let mut input = database_user();
    input.config = "{}".to_owned();
    input.breached = breached;
    input.row.as_mut().unwrap().password_reset_required = Some(PydanticBool(flagged));
    input.failure = failure.map(str::to_owned);
    if !database {
        input.env.remove("DATABASE_URL");
    }
    let outcome = run(&input).await.unwrap();
    assert_eq!(
        outcome.effects.iter().map(Effect::name).collect::<Vec<_>>(),
        effects
    );
    assert_eq!(outcome.failed_counter, !succeeds);
    assert_eq!(
        outcome.warnings,
        if failure == Some("stamp") {
            vec!["breach_stamp"]
        } else {
            Vec::new()
        }
    );
    if !succeeds {
        assert!(outcome.result.is_none());
        return;
    }
    assert_user_session(outcome, breached || flagged);
}

fn assert_user_session(outcome: Outcome, reset: bool) {
    let result = outcome.result.unwrap();
    assert_eq!(result.password_reset_required, reset);
    assert_eq!(result.user_id, "alice");
    assert_eq!(result.user_email.as_deref(), Some("alice@example.com"));
    let Effect::Key { request } = outcome.effects.last().unwrap() else {
        panic!("key missing")
    };
    assert_eq!(request.user_role.as_deref(), Some("internal_user"));
    assert_eq!(request.user_id, "alice");
    assert_eq!(
        request.metadata.as_ref().unwrap().login_method,
        LoginMethod::UsernamePassword
    );
    assert_eq!(
        request.metadata.as_ref().unwrap().password_reset_required,
        reset.then_some(true)
    );
    assert_eq!(
        request.allowed_routes,
        reset.then(|| vec!["/user/password/change", "/session/logout"])
    );
}

#[rstest]
#[case::experimental_mints_after_key(false)]
#[case::experimental_prefers_email_row(true)]
#[tokio::test]
async fn experimental_session(#[case] existing: bool) {
    let mut input = Scenario::default();
    input
        .env
        .insert("EXPERIMENTAL_UI_LOGIN".to_owned(), "true".to_owned());
    if existing {
        input.row = database_user().row;
    }
    let outcome = run(&input).await.unwrap();
    let result = outcome.result.unwrap();
    assert!(result.key.expose_secret().starts_with("litellm_login_"));
    assert_eq!(
        outcome.effects.iter().map(Effect::name).collect::<Vec<_>>(),
        ["email", "admin", "key", "experimental"]
    );
    let Effect::Experimental { user_id } = outcome.effects.last().unwrap() else {
        panic!("encrypted token missing")
    };
    assert_eq!(user_id, if existing { "alice" } else { "default_user_id" });
    assert!(!outcome.failed_counter);
}

#[rstest]
#[case::rehash_prefix_skip((true, true), vec!["email", "key"])]
#[case::no_global_database((false, false), vec!["email", "key"])]
#[tokio::test]
async fn rehash_conditions(#[case] flags: (bool, bool), #[case] effects: Vec<&str>) {
    let (scrypt, global_db) = flags;
    let mut input = database_user();
    input.database.global_db = global_db;
    if scrypt {
        input.row.as_mut().unwrap().password = Some(SecretString::from(
            "scrypt:AAECAwQFBgcICQoLDA0ODx1Hv3tNBnic5gedoiP9VrMdNNYQltZrnQ2BXv57yZCs",
        ));
    }
    let outcome = run(&input).await.unwrap();
    assert!(outcome.error.is_none());
    assert_eq!(
        outcome.effects.iter().map(Effect::name).collect::<Vec<_>>(),
        effects
    );
}

#[rstest]
#[case::naive("1969-12-31T00:00:00", true)]
#[case::future("1970-01-01T00:00:01Z", false)]
#[case::offset("1970-01-01T00:00:00+01:00", false)]
#[tokio::test]
async fn breach_naive_and_future_time(#[case] timestamp: &str, #[case] due: bool) {
    let mut input = database_user();
    input.config = "{}".to_owned();
    input.row.as_mut().unwrap().last_breach_check_at =
        Some(serde_json::from_str(&format!("\"{timestamp}\"")).unwrap());
    let outcome = run(&input).await.unwrap();
    assert!(outcome.error.is_none());
    assert_eq!(
        outcome
            .effects
            .iter()
            .any(|effect| matches!(effect, Effect::Screen)),
        due
    );
}

#[rstest]
#[case::enabled(false)]
#[case::disabled(true)]
#[tokio::test]
async fn invalid_message_matches_env_policy(#[case] disabled: bool) {
    let mut input = database_user();
    input.config = format!("general_settings: {{disable_env_credential_login: {disabled}}}");
    input.password = SecretString::from("wrong");
    let wrong = run(&input).await.unwrap().error.unwrap();
    input.row = None;
    let unknown = run(&input).await.unwrap().error.unwrap();
    assert_eq!(wrong.message, unknown.message);
    assert_eq!(wrong.message.contains("UI_USERNAME"), !disabled);
    assert_eq!(wrong.param.as_deref(), Some("invalid_credentials"));
}

#[tokio::test]
async fn ui_token_fields() {
    let mut input = Scenario {
        config: "general_settings: {litellm_key_header_name: null}\nlitellm_settings: {key_generation_settings: {personal_key_generation: {allowed_user_roles: [proxy_admin]}}}".to_owned(),
        env: BTreeMap::from([("DATABASE_URL".to_owned(), String::new())]),
        username: "admin".to_owned(),
        password: SecretString::from("master"),
        master: Some(SecretString::from("master")),
        row: None,
        gates: GateState { sso_ready: false, blocked: false },
        database: DatabaseState { db_client: true, global_db: true },
        now: DateTime::UNIX_EPOCH,
        breached: false,
        failure: None,
        previous_failure: true,
    };
    input
        .env
        .insert("SERVER_ROOT_PATH".to_owned(), "/proxy".to_owned());
    input
        .env
        .insert("LITELLM_UI_SESSION_DURATION".to_owned(), "30s".to_owned());
    let outcome = run(&input).await.unwrap();
    check_ui_claims(outcome.cookie.unwrap().claims);
}

fn check_ui_claims(claims: JsonData) {
    let JsonData::Object(fields) = claims else {
        panic!("expected cookie object")
    };
    assert_eq!(fields.get("auth_header_name"), Some(&JsonData::Null));
    assert_eq!(
        fields.get("server_root_path"),
        Some(&JsonData::String("/proxy".to_owned()))
    );
    assert_eq!(
        fields.get("exp"),
        Some(&JsonData::Number(Number::from(30_i64)))
    );
    assert_eq!(
        fields.get("disabled_non_admin_personal_key_creation"),
        Some(&JsonData::Bool(true))
    );
    assert_eq!(
        fields.get("login_method"),
        Some(&JsonData::String("username_password".to_owned()))
    );
    assert_eq!(
        fields.get("password_reset_required"),
        Some(&JsonData::Bool(false))
    );
    assert_eq!(
        fields.get("key"),
        Some(&JsonData::String("sk-fixture".to_owned()))
    );
    assert_eq!(fields.get("premium_user"), Some(&JsonData::Bool(false)));
}

#[tokio::test]
async fn missing_attribute_vs_null() {
    let missing: LiteLLMUserTable = serde_json::from_str(r#"{"user_id":"a"}"#).unwrap();
    let explicit: LiteLLMUserTable = serde_json::from_str(
        r#"{"user_id":"a","password":null,"user_role":null,"user_email":null}"#,
    )
    .unwrap();
    assert_eq!(missing.user_role, explicit.user_role);
    assert_eq!(missing.user_email, explicit.user_email);
    assert!(missing.password.is_none());
    let mut input = database_user();
    input.row = Some(explicit);
    let outcome = run(&input).await.unwrap();
    assert_eq!(outcome.error.unwrap().param.as_deref(), Some("password"));
}

mod native;
mod postgres;

#[rstest]
#[case::configured("operator", "p\u{e4}ss")]
#[case::explicit_empty("", "")]
#[tokio::test]
async fn configured_credential_flow(#[case] username: &str, #[case] password: &str) {
    let mut input = Scenario {
        username: username.to_owned(),
        password: SecretString::from(password),
        config: "general_settings: {password_policy_check_breached_passwords: false}".to_owned(),
        env: BTreeMap::from([("DATABASE_URL".to_owned(), String::new())]),
        master: Some(SecretString::from("master")),
        row: None,
        gates: GateState {
            sso_ready: false,
            blocked: false,
        },
        database: DatabaseState {
            db_client: true,
            global_db: true,
        },
        now: DateTime::UNIX_EPOCH,
        breached: false,
        failure: None,
        previous_failure: true,
    };
    input
        .env
        .insert("UI_USERNAME".to_owned(), username.to_owned());
    input
        .env
        .insert("UI_PASSWORD".to_owned(), password.to_owned());
    input.config = "litellm_settings: {max_ui_session_budget: 2.25}".to_owned();
    let outcome = run(&input).await.unwrap();
    assert!(outcome.error.is_none());
    let Effect::Key { request } = outcome.effects.last().unwrap() else {
        panic!("key missing")
    };
    assert_eq!(request.key_max_budget, Some(Decimal::new(225, 2)));
    assert_eq!(outcome.result.unwrap().key.expose_secret(), "sk-fixture");
}

#[tokio::test]
async fn disabled_env_admin_is_counted() {
    let input = Scenario {
        config: "general_settings: {disable_env_credential_login: true}".to_owned(),
        previous_failure: false,
        env: BTreeMap::from([("DATABASE_URL".to_owned(), String::new())]),
        username: "admin".to_owned(),
        password: SecretString::from("master"),
        master: Some(SecretString::from("master")),
        row: None,
        gates: GateState {
            sso_ready: false,
            blocked: false,
        },
        database: DatabaseState {
            db_client: true,
            global_db: true,
        },
        now: DateTime::UNIX_EPOCH,
        breached: false,
        failure: None,
    };
    let outcome = run(&input).await.unwrap();
    assert_eq!(
        outcome.error.unwrap().param.as_deref(),
        Some("invalid_credentials")
    );
    assert!(outcome.failed_counter);
    assert_eq!(
        outcome.effects.iter().map(Effect::name).collect::<Vec<_>>(),
        ["email"]
    );
}

#[tokio::test]
async fn experimental_failure_retains_key() {
    let mut input = Scenario::default();
    input
        .env
        .insert("EXPERIMENTAL_UI_LOGIN".to_owned(), "true".to_owned());
    input.failure = Some("experimental".to_owned());
    let outcome = run(&input).await.unwrap();
    assert_eq!(outcome.error.unwrap().status, "500");
    assert!(outcome.failed_counter);
    assert_eq!(
        outcome.effects.iter().map(Effect::name).collect::<Vec<_>>(),
        ["email", "admin", "key", "experimental"]
    );
}

#[rstest]
#[case::ordinary(false)]
#[case::premium(true)]
fn premium_and_nullable_identity(#[case] premium: bool) {
    let mut sections = Sections::default();
    sections.password_login.auth_header = Some(String::new());
    let result = LoginResult {
        user_id: "nullable-role".to_owned(),
        key: SecretString::from("sk-secret"),
        user_email: None,
        user_role: None,
        login_method: LoginMethod::UsernamePassword,
        password_reset_required: true,
    };
    let token = create_ui_token_object(&result, &sections, premium);
    assert_eq!(token.premium_user, premium);
    assert_eq!(token.auth_header_name, Some(""));
    assert!(token.identity.user_role.is_none());
    assert!(token.identity.password_reset_required);
    assert!(!token.personal_key_creation_disabled);
    assert_eq!(token.server_root_path, "");
    assert!(!format!("{token:?}").contains("sk-secret"));
}
