use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use crate::key_delegation::error::DelegationError;
use crate::key_patch_fields::Row;
use crate::user_update::authz::check_self_protected_fields;
use crate::user_update::error::{UpdateDetail, UserUpdateError};
use crate::user_update::tests::fixtures::Scripted;

use super::support::{admin, internal, parse, row, run};

fn http_failure(failure: UserUpdateError) -> (u16, UpdateDetail) {
    let UserUpdateError::Http { status, detail } = failure else {
        panic!("expected an HTTPException, found {failure:?}");
    };
    (status, detail)
}

#[tokio::test]
async fn permission_before_password() {
    let effects = Scripted::connected();
    let failure = run(
        r#"{"user_id":"u-1","permissions":{},"password":"X"}"#,
        &internal("u-1"),
        &effects,
    )
    .await
    .expect_err("a non-admin cannot set permissions");

    let UserUpdateError::Delegation(error) = &failure else {
        panic!("expected a delegation failure, found {failure:?}");
    };
    assert_eq!(error.as_ref(), &DelegationError::Permissions);
    let exception = failure.route_exception();
    assert_eq!(exception.code, "403");
    assert_eq!(
        exception.message,
        "{'error': 'Only proxy admins can set `permissions`.'}"
    );
    assert!(effects.order().is_empty());
}

#[tokio::test]
async fn password_before_target_authz() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(r#"{"user_id":"u-2"}"#)];
    effects.hash_error = Some(UserUpdateError::http(
        400,
        "the password policy rejected the value",
    ));
    let failure = run(
        r#"{"user_id":"u-2","password":"weak"}"#,
        &internal("u-1"),
        &effects,
    )
    .await
    .expect_err("the password fails before the target authorization");

    let (status, detail) = http_failure(failure);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        UpdateDetail::Text(String::from("the password policy rejected the value"))
    );
    assert_eq!(effects.order(), vec!["hash"]);
}

#[tokio::test]
async fn role_change_admin_only() {
    let effects = Scripted::connected();
    let failure = run(
        r#"{"user_id":"admin","user_role":"internal_user"}"#,
        &internal("admin"),
        &effects,
    )
    .await
    .expect_err("a non-admin cannot change a role");

    let (status, detail) = http_failure(failure);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        UpdateDetail::Text(String::from("Only proxy admins can modify user roles."))
    );
    assert!(!effects.executed("update"));

    let allowed = Scripted::connected();
    run(
        r#"{"user_id":"u-1","user_role":"internal_user"}"#,
        &admin(),
        &allowed,
    )
    .await
    .expect("a proxy admin changes a role");
    let values = allowed.values().expect("the update payload");
    assert_eq!(
        values.get("user_role"),
        Some(&JsonData::String(String::from("internal_user")))
    );
}

#[tokio::test]
async fn self_allowed_fields() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(r#"{"user_id":"u-1","user_alias":"Old"}"#)];
    run(
        r#"{"user_id":"u-1","user_alias":"New"}"#,
        &internal("u-1"),
        &effects,
    )
    .await
    .expect("a non-admin updates their own allowed field");

    let values = effects.values().expect("the update payload");
    assert_eq!(
        values.get("user_alias"),
        Some(&JsonData::String(String::from("New")))
    );
}

#[tokio::test]
async fn other_user_denied() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(r#"{"user_id":"u-2"}"#)];
    let failure = run(
        r#"{"user_id":"u-2","user_alias":"New"}"#,
        &internal("u-1"),
        &effects,
    )
    .await
    .expect_err("a non-admin cannot update another user");

    let (status, detail) = http_failure(failure);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        UpdateDetail::Error(String::from(
            "User does not have permission to update this user. Only PROXY_ADMIN can update other users."
        ))
    );
    assert!(!effects.executed("update"));
}

#[tokio::test]
async fn silent_create_admin_only() {
    let effects = Scripted::connected();
    let failure = run(r#"{"user_id":"u-2"}"#, &internal("u-1"), &effects)
        .await
        .expect_err("a non-admin cannot create through the update route");

    let (status, detail) = http_failure(failure);
    assert_eq!(status, 404);
    assert_eq!(
        detail,
        UpdateDetail::Error(String::from(
            "User not found. Only PROXY_ADMIN can create users via /user/update; use /user/new instead."
        ))
    );

    let allowed = Scripted::connected();
    run(r#"{"user_id":"u-2"}"#, &admin(), &allowed)
        .await
        .expect("a proxy admin creates through the id upsert");
    assert!(allowed.executed("update"));
}

#[rstest]
#[case::max_budget(r#"{"user_id":"u-1","max_budget":10}"#, "max_budget")]
#[case::spend_null(r#"{"user_id":"u-1","spend":null}"#, "spend")]
#[case::empty_permission(r#"{"user_id":"u-1","object_permission":{}}"#, "object_permission")]
#[case::empty_mcp_list(
    r#"{"user_id":"u-1","object_permission":{"mcp_servers":[]}}"#,
    "object_permission"
)]
#[tokio::test]
async fn self_protected_fields(#[case] request: &str, #[case] field: &str) {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(r#"{"user_id":"u-1"}"#)];
    let failure = run(request, &internal("u-1"), &effects)
        .await
        .expect_err("a non-admin cannot touch a protected own field");

    let (status, detail) = http_failure(failure);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        UpdateDetail::Error(format!(
            "Non-admin users cannot modify '{field}' on their own record. Contact your proxy admin."
        ))
    );
    assert!(!effects.executed("update"));
}

#[tokio::test]
async fn self_protected_fields_admin_self() {
    let mut admin_self = Scripted::connected();
    admin_self.rows = vec![row(r#"{"user_id":"admin"}"#)];
    run(
        r#"{"user_id":"admin","max_budget":10}"#,
        &admin(),
        &admin_self,
    )
    .await
    .expect("a proxy admin changes their own budget");
}

#[tokio::test]
async fn protected_field_error_order() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(r#"{"user_id":"u-1"}"#)];
    let failure = run(
        r#"{"user_id":"u-1","max_budget":1,"spend":0}"#,
        &internal("u-1"),
        &effects,
    )
    .await
    .expect_err("the first protected field names the refusal");
    let (_, detail) = http_failure(failure);
    assert_eq!(
        detail,
        UpdateDetail::Error(String::from(
            "Non-admin users cannot modify 'max_budget' on their own record. Contact your proxy admin."
        ))
    );

    let mut second = Scripted::connected();
    second.rows = vec![row(r#"{"user_id":"u-1"}"#)];
    let second_failure = run(
        r#"{"user_id":"u-1","spend":0,"object_permission":{}}"#,
        &internal("u-1"),
        &second,
    )
    .await
    .expect_err("spend precedes object_permission");
    let (_, second_detail) = http_failure(second_failure);
    assert_eq!(
        second_detail,
        UpdateDetail::Error(String::from(
            "Non-admin users cannot modify 'spend' on their own record. Contact your proxy admin."
        ))
    );
}

#[tokio::test]
async fn empty_user_id_keeps_self_protection() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(r#"{"user_id":"u-1","user_email":"self@example.com"}"#)];
    let failure = run(
        r#"{"user_id":"","user_email":"self@example.com","max_budget":10}"#,
        &internal("u-1"),
        &effects,
    )
    .await
    .expect_err("an empty id falls back to the stored user, which is the caller");

    let (status, detail) = http_failure(failure);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        UpdateDetail::Error(String::from(
            "Non-admin users cannot modify 'max_budget' on their own record. Contact your proxy admin."
        ))
    );
    assert!(!effects.executed("update"));
}

#[test]
fn other_user_target_is_not_a_self_update() {
    let request = parse(r#"{"user_id":"u-2","max_budget":10}"#);
    let existing = row(r#"{"user_id":"u-2"}"#);
    check_self_protected_fields(&request, &internal("u-1"), Some(&existing), &Row::new())
        .expect("a non-admin naming another user is not writing their own record");
}
