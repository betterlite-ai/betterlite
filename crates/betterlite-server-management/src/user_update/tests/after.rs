use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use rstest::rstest;

use crate::user_update::entitlement::entitlement_cache_keys;
use crate::user_update::error::UserUpdateError;
use crate::user_update::tests::fixtures::{Scripted, ScriptedFailure, Step};

use super::support::{admin, row, run, run_changed_by};

fn position(effects: &Scripted, name: &str) -> Option<usize> {
    effects.order().iter().position(|step| *step == name)
}

fn password_request() -> &'static str {
    r#"{"user_id":"u-1","password":"N3w!Passw0rd"}"#
}

#[tokio::test]
async fn password_revokes_all_after_write() {
    let effects = Scripted::connected();
    run(password_request(), &admin(), &effects)
        .await
        .expect("the password update succeeds");

    let update = position(&effects, "update").expect("the write ran");
    let revoke = position(&effects, "revoke").expect("every session is revoked");
    assert!(update < revoke);
    let revoked = effects.steps().into_iter().find_map(|step| match step {
        Step::Revoke { user_id } => Some(user_id),
        Step::Hash { .. }
        | Step::FindFirst { .. }
        | Step::PrepareMetadata { .. }
        | Step::UpsertPermission { .. }
        | Step::Update { .. }
        | Step::Insert { .. }
        | Step::Audit { .. }
        | Step::InvalidateSpend { .. }
        | Step::Evict { .. }
        | Step::DeleteKey { .. }
        | Step::EmailMatches { .. }
        | Step::Reread { .. } => None,
    });
    assert_eq!(revoked, Some(String::from("u-1")));

    let values = effects.values().expect("the update payload");
    assert_eq!(
        values.get("password_reset_required"),
        Some(&JsonData::Bool(true))
    );
}

#[tokio::test]
async fn password_revoke_failure_success() {
    let mut effects = Scripted::connected();
    effects.failures.insert(ScriptedFailure::Revoke);
    run(password_request(), &admin(), &effects)
        .await
        .expect("a swallowed revocation failure does not undo the write");

    assert!(effects.executed("update"));
    assert!(effects.executed("revoke"));
}

#[tokio::test]
async fn audit_missing_and_warning() {
    missing_reread_skips_audit().await;
    failing_reread_warns_and_continues().await;
    sink_failure_is_swallowed().await;
    changed_audit_carries_before_and_after().await;
    caller_is_the_default_changed_by().await;
}

async fn missing_reread_skips_audit() {
    let missing = Scripted::connected();
    run(r#"{"user_id":"u-1","user_alias":"A"}"#, &admin(), &missing)
        .await
        .expect("a missing reread skips the audit");
    assert!(missing.executed("reread"));
    assert!(!missing.executed("audit"));
}

async fn failing_reread_warns_and_continues() {
    let mut failing = Scripted::connected();
    failing.failures.insert(ScriptedFailure::Reread);
    run(r#"{"user_id":"u-1","user_alias":"A"}"#, &admin(), &failing)
        .await
        .expect("a reread failure warns and continues");
    assert!(!failing.executed("audit"));
}

async fn sink_failure_is_swallowed() {
    let mut failing_sink = Scripted::connected();
    failing_sink.reread = Some(row(r#"{"user_id":"u-1","user_alias":"New"}"#));
    failing_sink.failures.insert(ScriptedFailure::Audit);
    run(
        r#"{"user_id":"u-1","user_alias":"New"}"#,
        &admin(),
        &failing_sink,
    )
    .await
    .expect("a failed audit sink warns and the update still succeeds");
    assert!(failing_sink.executed("audit"));
}

async fn changed_audit_carries_before_and_after() {
    let mut audited = Scripted::connected();
    audited.rows = vec![row(r#"{"user_id":"u-1","user_alias":"Old"}"#)];
    audited.reread = Some(row(r#"{"user_id":"u-1","user_alias":"New"}"#));
    run_changed_by(
        r#"{"user_id":"u-1","user_alias":"New"}"#,
        &admin(),
        &audited,
        Some("changer"),
    )
    .await
    .expect("the audit is scheduled");

    let audit = audit_record(&audited).expect("the audit sink was handed a future");
    assert_eq!(audit.0, "u-1");
    assert_eq!(audit.1, Some(String::from("changer")));
    let before: JsonData = serde_json::from_str(&audit.2.expect("the before value")).expect("JSON");
    let after: JsonData = serde_json::from_str(&audit.3).expect("JSON");
    let (JsonData::Object(before_fields), JsonData::Object(after_fields)) = (before, after) else {
        panic!("both audit values are JSON objects");
    };
    assert_eq!(
        before_fields.get("user_alias"),
        Some(&JsonData::String(String::from("Old")))
    );
    assert_eq!(
        after_fields.get("user_alias"),
        Some(&JsonData::String(String::from("New")))
    );
}

async fn caller_is_the_default_changed_by() {
    let mut default_caller = Scripted::connected();
    default_caller.rows = vec![row(r#"{"user_id":"admin","user_alias":"Old"}"#)];
    default_caller.reread = Some(row(r#"{"user_id":"admin","user_alias":"New"}"#));
    run(
        r#"{"user_id":"admin","user_alias":"New"}"#,
        &admin(),
        &default_caller,
    )
    .await
    .expect("the audit names the caller when no changed-by is passed");
    let changed_by = audit_record(&default_caller).map(|audit| audit.1);
    assert_eq!(changed_by, Some(Some(String::from("admin"))));
}

fn audit_record(effects: &Scripted) -> Option<(String, Option<String>, Option<String>, String)> {
    effects.steps().into_iter().find_map(|step| match step {
        Step::Audit {
            user_id,
            changed_by,
            before_value,
            after_value,
        } => Some((user_id, changed_by, before_value, after_value)),
        Step::Hash { .. }
        | Step::FindFirst { .. }
        | Step::PrepareMetadata { .. }
        | Step::UpsertPermission { .. }
        | Step::Update { .. }
        | Step::Insert { .. }
        | Step::Revoke { .. }
        | Step::InvalidateSpend { .. }
        | Step::Evict { .. }
        | Step::DeleteKey { .. }
        | Step::EmailMatches { .. }
        | Step::Reread { .. } => None,
    })
}

#[tokio::test]
async fn email_insert_audit_warning() {
    let effects = Scripted::connected();
    // LiteLLM's warning call subscripts the bare insert row and raises, so the route answers 400.
    let failure = run(r#"{"user_email":"audit@example.com"}"#, &admin(), &effects)
        .await
        .expect_err("the bare insert row fails the audit step instead of scheduling it");
    assert!(matches!(
        &failure,
        UserUpdateError::Plain(message) if message.as_str() == "the inserted row cannot be audited"
    ));
    let exception = failure.route_exception();
    assert_eq!(
        exception.message,
        "Authentication Error, the inserted row cannot be audited"
    );
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param, Some(String::from("None")));
    assert_eq!(exception.code, "400");

    assert!(effects.executed("insert"));
    assert!(!effects.executed("reread"));
    assert!(!effects.executed("audit"));
}

#[tokio::test]
async fn spend_zero_invalidates() {
    let effects = Scripted::connected();
    run(r#"{"user_id":"u-1","spend":0}"#, &admin(), &effects)
        .await
        .expect("a zero spend is still a direct change");

    let update = position(&effects, "update").expect("the write ran");
    let invalidate = position(&effects, "invalidate_spend").expect("the counter is dropped");
    assert!(update < invalidate);
    let key = effects.steps().into_iter().find_map(|step| match step {
        Step::InvalidateSpend { user_id } => Some(user_id),
        Step::Hash { .. }
        | Step::FindFirst { .. }
        | Step::PrepareMetadata { .. }
        | Step::UpsertPermission { .. }
        | Step::Update { .. }
        | Step::Insert { .. }
        | Step::Revoke { .. }
        | Step::Audit { .. }
        | Step::Evict { .. }
        | Step::DeleteKey { .. }
        | Step::EmailMatches { .. }
        | Step::Reread { .. } => None,
    });
    assert_eq!(key, Some(String::from("u-1")));
}

#[rstest]
#[case::max_budget(r#"{"user_id":"u-1","max_budget":5}"#, true)]
#[case::model_max_budget(r#"{"user_id":"u-1","model_max_budget":{"gpt-4":1}}"#, true)]
#[case::metadata(r#"{"user_id":"u-1","metadata":{"team":"x"}}"#, true)]
#[case::alias_only(r#"{"user_id":"u-1","user_alias":"A"}"#, false)]
#[case::duration_only(r#"{"user_id":"u-1","budget_duration":"30d"}"#, false)]
#[tokio::test]
async fn budget_metadata_broadcast_predicate(#[case] body: &str, #[case] evicts: bool) {
    let effects = Scripted::connected();
    run(body, &admin(), &effects)
        .await
        .expect("the update succeeds");
    assert_eq!(
        effects.executed("evict"),
        evicts,
        "the eviction decision for {body}"
    );
}

#[tokio::test]
async fn failure_write_order() {
    spend_failure_surfaces_after_write().await;
    eviction_failure_stops_entitlement_deletes().await;
}

async fn spend_failure_surfaces_after_write() {
    let mut spending = Scripted::connected();
    spending.rows = vec![row(
        r#"{"user_id":"u-1","object_permission_id":"perm-old"}"#,
    )];
    spending.permission_id = Some(String::from("perm-new"));
    spending.failures.insert(ScriptedFailure::Spend);
    let failure = run(
        r#"{"user_id":"u-1","spend":5,"object_permission":{"mcp_servers":["github"]}}"#,
        &admin(),
        &spending,
    )
    .await
    .expect_err("the spend invalidation failure surfaces after persistence");
    assert!(matches!(
        failure,
        UserUpdateError::Plain(message) if message == "the spend counter failed"
    ));
    assert!(spending.executed("update"));
    assert!(spending.executed("invalidate_spend"));
    assert!(!spending.executed("evict"));
    assert!(!spending.executed("delete_key"));
}

async fn eviction_failure_stops_entitlement_deletes() {
    let mut evicting = Scripted::connected();
    evicting.rows = vec![row(
        r#"{"user_id":"u-1","object_permission_id":"perm-old"}"#,
    )];
    evicting.permission_id = Some(String::from("perm-new"));
    evicting.failures.insert(ScriptedFailure::Evict);
    let failure = run(
        r#"{"user_id":"u-1","max_budget":5,"object_permission":{"mcp_servers":["github"]}}"#,
        &admin(),
        &evicting,
    )
    .await
    .expect_err("the eviction failure stops the entitlement deletes");
    assert!(matches!(
        failure,
        UserUpdateError::Plain(message) if message == "the eviction failed"
    ));
    assert!(evicting.executed("update"));
    assert!(!evicting.executed("delete_key"));
}

#[tokio::test]
async fn entitlement_both_ids_and_link() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(
        r#"{"user_id":"u-1","object_permission_id":"perm-old"}"#,
    )];
    effects.permission_id = Some(String::from("perm-new"));
    run(
        r#"{"user_id":"u-1","object_permission":{"mcp_servers":["github"]}}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the new entitlement is linked");

    assert_eq!(
        effects.deleted_keys(),
        vec![
            String::from("object_permission_id:perm-old"),
            String::from("object_permission_id:perm-new"),
            String::from("user_object_permission_id:u-1"),
            String::from("u-1"),
        ]
    );
}

#[tokio::test]
async fn entitlement_dedup_and_null_user() {
    assert_eq!(
        entitlement_cache_keys(Some("perm-a"), Some("perm-a"), Some("u-1")),
        vec![
            String::from("object_permission_id:perm-a"),
            String::from("user_object_permission_id:u-1"),
            String::from("u-1"),
        ]
    );
    assert_eq!(
        entitlement_cache_keys(Some("perm-a"), None, None),
        vec![String::from("object_permission_id:perm-a")]
    );
    assert!(entitlement_cache_keys(None, None, None).is_empty());

    let mut effects = Scripted::connected();
    effects.rows = vec![row(r#"{"user_id":"u-1","object_permission_id":"perm-a"}"#)];
    effects.permission_id = Some(String::from("perm-a"));
    run(
        r#"{"user_id":"u-1","object_permission":{"mcp_servers":["github"]}}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the unchanged id is invalidated once");
    assert_eq!(
        effects.deleted_keys(),
        vec![
            String::from("object_permission_id:perm-a"),
            String::from("user_object_permission_id:u-1"),
            String::from("u-1"),
        ]
    );
}

#[tokio::test]
async fn entitlement_failure_continues() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(
        r#"{"user_id":"u-1","object_permission_id":"perm-old"}"#,
    )];
    effects.permission_id = Some(String::from("perm-new"));
    effects
        .failing_keys
        .insert(String::from("user_object_permission_id:u-1"));
    run(
        r#"{"user_id":"u-1","object_permission":{"mcp_servers":["github"]}}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("one failed deletion does not stop the others");

    assert_eq!(
        effects.deleted_keys(),
        vec![
            String::from("object_permission_id:perm-old"),
            String::from("object_permission_id:perm-new"),
            String::from("user_object_permission_id:u-1"),
            String::from("u-1"),
        ]
    );
}

#[tokio::test]
async fn response_password_shapes() {
    nested_dict_response_strips_password().await;
    bare_insert_response_is_never_returned().await;
}

async fn nested_dict_response_strips_password() {
    let mut effects = Scripted::connected();
    let mut nested = BTreeMap::new();
    nested.insert("user_id".to_owned(), JsonData::String(String::from("u-1")));
    nested.insert(
        "password".to_owned(),
        JsonData::String(String::from("hashed")),
    );
    let mut response = BTreeMap::new();
    response.insert("user_id".to_owned(), JsonData::String(String::from("u-1")));
    response.insert(
        "password".to_owned(),
        JsonData::String(String::from("hashed")),
    );
    response.insert("data".to_owned(), JsonData::Object(nested));
    effects.update_response = Some(JsonData::Object(response));
    let returned = run(password_request(), &admin(), &effects)
        .await
        .expect("the update succeeds");
    let JsonData::Object(fields) = returned else {
        panic!("the response is an object");
    };
    assert!(!fields.contains_key("password"));
    let Some(JsonData::Object(data)) = fields.get("data") else {
        panic!("the nested row survives");
    };
    assert!(!data.contains_key("password"));
    assert_eq!(
        data.get("user_id"),
        Some(&JsonData::String(String::from("u-1")))
    );
}

async fn bare_insert_response_is_never_returned() {
    let mut bare = Scripted::connected();
    let mut inserted = BTreeMap::new();
    inserted.insert(
        "user_id".to_owned(),
        JsonData::String(String::from("u-new")),
    );
    inserted.insert(
        "password".to_owned(),
        JsonData::String(String::from("hashed")),
    );
    bare.insert_response = Some(JsonData::Object(inserted));
    let failure = run(
        r#"{"user_email":"bare@example.com","password":"N3w!Passw0rd"}"#,
        &admin(),
        &bare,
    )
    .await
    .expect_err("the bare insert row fails the audit step and never reaches the caller");
    assert!(matches!(
        &failure,
        UserUpdateError::Plain(message) if message.as_str() == "the inserted row cannot be audited"
    ));
}

#[tokio::test]
async fn http_error_auth_mapping() {
    let text = UserUpdateError::http(403, "Only proxy admins can modify user roles.");
    let exception = text.route_exception();
    assert_eq!(
        exception.message,
        "Only proxy admins can modify user roles."
    );
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param, Some(String::from("None")));
    assert_eq!(exception.code, "403");

    let detail = UserUpdateError::http_error(404, "User not found.");
    let error_exception = detail.route_exception();
    assert_eq!(error_exception.message, "{'error': 'User not found.'}");
    assert_eq!(error_exception.error_type, "auth_error");
    assert_eq!(error_exception.param, Some(String::from("None")));
    assert_eq!(error_exception.code, "404");
}

#[tokio::test]
async fn proxy_error_passthrough() {
    let original = ProxyException::new(ProxyExceptionInit {
        message: String::from("budget must be positive"),
        error_type: String::from("bad_request_error"),
        param: Some(String::from("budget")),
        code: ExceptionCode::Status(422),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let error = UserUpdateError::from(original.clone());
    assert_eq!(error.route_exception(), original);
}

#[tokio::test]
async fn ordinary_error_400() {
    let error = UserUpdateError::Plain(String::from("boom"));
    let exception = error.route_exception();
    assert_eq!(exception.message, "Authentication Error, boom");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param, Some(String::from("None")));
    assert_eq!(exception.code, "400");
}
