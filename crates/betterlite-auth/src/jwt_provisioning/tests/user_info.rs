use crate::jwt_provisioning::fixtures::rows::{claims, jwt_auth_settings};
use crate::jwt_provisioning::user_info::get_user_info;

// With no id field configured the email is the id; a configured id field keeps the claim.
#[test]
fn email_id_fallback() {
    let document = r#"{"sub":"subject-1","email":"a@example.com"}"#;
    let fallback = jwt_auth_settings(r#"{"user_email_jwt_field":"email"}"#);
    let info = get_user_info(&claims(document, &fallback)).unwrap();
    assert_eq!(info.user_id.as_deref(), Some("a@example.com"));
    assert_eq!(info.user_email.as_deref(), Some("a@example.com"));
    assert_eq!(info.valid_user_email, None);

    let configured =
        jwt_auth_settings(r#"{"user_id_jwt_field":"sub","user_email_jwt_field":"email"}"#);
    let configured_info = get_user_info(&claims(document, &configured)).unwrap();
    assert_eq!(configured_info.user_id.as_deref(), Some("subject-1"));
}

// An enforced domain with no email claim is invalid, and the id stays absent with no email to copy.
#[test]
fn missing_enforced_email() {
    let settings = jwt_auth_settings(
        r#"{"user_email_jwt_field":"email","user_allowed_email_domain":"example.com"}"#,
    );
    let info = get_user_info(&claims(r#"{"sub":"subject-1"}"#, &settings)).unwrap();
    assert_eq!(info.user_email, None);
    assert_eq!(info.user_id, None);
    assert_eq!(info.valid_user_email, Some(false));
}

// No configured domain reports None; a configured one reports the B761 answer in both directions.
#[test]
fn domain_check_disabled() {
    let disabled = jwt_auth_settings(r#"{"user_email_jwt_field":"email"}"#);
    let info = get_user_info(&claims(r#"{"email":"a@other.test"}"#, &disabled)).unwrap();
    assert_eq!(info.valid_user_email, None);

    let enforced = jwt_auth_settings(
        r#"{"user_email_jwt_field":"email","user_allowed_email_domain":"example.com"}"#,
    );
    let allowed = get_user_info(&claims(r#"{"email":"a@example.com"}"#, &enforced)).unwrap();
    assert_eq!(allowed.valid_user_email, Some(true));
    let denied = get_user_info(&claims(r#"{"email":"a@other.test"}"#, &enforced)).unwrap();
    assert_eq!(denied.valid_user_email, Some(false));
}
