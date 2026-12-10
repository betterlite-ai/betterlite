use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::key_patch_fields::error::KeyPatchError;
use crate::object_permissions::ambiguity::AmbiguityError;
use crate::object_permissions::error::ObjectPermissionError;
use crate::password_policy::error::PasswordError;
use crate::ui_sessions::error::UiSessionError;
use crate::user_fields::password::PasswordFieldError;
use crate::user_update::error::UserUpdateError;
use crate::user_update::store::WriteFieldsError;

// An ordinary dependency failure answers as 400 auth_error with "Authentication Error, " before its text.
fn assert_plain(error: &UserUpdateError, message: &str) {
    let exception = error.route_exception();
    assert_eq!(exception.message, message);
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param, Some(String::from("None")));
    assert_eq!(exception.code, "400");
}

#[test]
fn decode_and_write_fields_render_as_plain_failures() {
    assert_plain(
        &UserUpdateError::from(DecodeError::MissingKeyIdentifier),
        "Authentication Error, either key or key_alias must be provided",
    );
    assert_plain(
        &UserUpdateError::from(WriteFieldsError::Column { field: "spend" }),
        "Authentication Error, the spend value does not fit its column",
    );
    assert_plain(
        &UserUpdateError::from(WriteFieldsError::UnknownKey {
            field: String::from("params"),
        }),
        "Authentication Error, the key payload field params is not a column",
    );
    assert_plain(
        &UserUpdateError::from(WriteFieldsError::UnknownUser {
            field: String::from("user_name"),
        }),
        "Authentication Error, the user payload field user_name is not a column",
    );
}

#[test]
fn password_policy_failures_keep_the_validation_answer() {
    let policy = PasswordError::Policy {
        requirements: String::from("be long enough"),
    };
    let exception =
        UserUpdateError::from(PasswordFieldError::Check(policy.clone())).route_exception();
    assert_eq!(exception.message, policy.to_string());
    assert_eq!(exception.error_type, "validation_error");
    assert_eq!(exception.param, Some(String::from("password")));
    assert_eq!(exception.code, "400");

    assert_plain(
        &UserUpdateError::from(PasswordFieldError::NotText),
        "Authentication Error, the password field must be a string",
    );
}

#[test]
fn ui_session_password_failures_keep_the_validation_answer() {
    let policy = PasswordError::Breached;
    let exception =
        UserUpdateError::from(UiSessionError::Password(policy.clone())).route_exception();
    assert_eq!(exception.message, policy.to_string());
    assert_eq!(exception.error_type, "validation_error");
    assert_eq!(exception.param, Some(String::from("password")));
    assert_eq!(exception.code, "400");

    assert_plain(
        &UserUpdateError::from(UiSessionError::NotUiSession),
        "Authentication Error, Only UI session tokens can be revoked through this endpoint.",
    );
}

#[test]
fn guard_failures_keep_their_status_and_detail_shape() {
    let exception = UserUpdateError::from(ManagementGuardError::NonFiniteSpend {
        received: String::from("inf"),
    })
    .route_exception();
    assert_eq!(
        exception.message,
        "{'error': 'spend must be a finite number. Received: inf'}"
    );
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param, Some(String::from("None")));
    assert_eq!(exception.code, "400");

    assert_plain(
        &UserUpdateError::from(ManagementGuardError::MetadataNotAnObject {
            field: String::from("team_id"),
        }),
        "Authentication Error, metadata is not a JSON object, so team_id cannot move into it",
    );
}

#[test]
fn ambiguous_object_permissions_keep_their_400_error_detail() {
    let exception = UserUpdateError::from(ObjectPermissionError::Ambiguous(
        AmbiguityError::Ambiguous {
            collisions: String::from("github"),
        },
    ))
    .route_exception();
    assert_eq!(
        exception.message,
        "{'error': 'Ambiguous mcp_tool_permissions key: github. Key tool permissions by server_id when servers share a name or alias.'}"
    );
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param, Some(String::from("None")));
    assert_eq!(exception.code, "400");

    assert_plain(
        &UserUpdateError::from(ObjectPermissionError::PrismaClientMissing),
        "Authentication Error, Prisma client not found",
    );
}

#[test]
fn key_patch_failures_keep_their_three_answers() {
    let missing = UserUpdateError::from(KeyPatchError::KeyNotFound).route_exception();
    assert_eq!(missing.message, "Key not found.");
    assert_eq!(missing.error_type, "auth_error");
    assert_eq!(missing.param, Some(String::from("None")));
    assert_eq!(missing.code, "404");

    let exception = UserUpdateError::from(KeyPatchError::NonFiniteBudget {
        field: "max_budget",
        received: String::from("inf"),
    })
    .route_exception();
    assert_eq!(
        exception.message,
        "{'error': 'max_budget must be a non-negative finite number. Received: inf'}"
    );
    assert_eq!(exception.code, "400");

    assert_plain(
        &UserUpdateError::from(KeyPatchError::StoredRowShape),
        "Authentication Error, the stored key row is not a JSON object",
    );
}
