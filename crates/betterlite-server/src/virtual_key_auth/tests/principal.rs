use secrecy::SecretString;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_auth::auth_key_validation::request_identity::request_identity;
use rstest::rstest;

use crate::virtual_key_auth::ports::PrincipalProjection;
use crate::virtual_key_auth::tests::support::*;

#[tokio::test]
async fn no_master_internal_user() {
    let state = state_yaml("");
    let resolved = build(
        &state,
        None,
        request(
            "GET",
            "/v1/models",
            &[("authorization", "Bearer sk-user")],
            "",
        ),
    )
    .await
    .expect("without a master key the supplied key is trusted as an internal user");
    let view = token_view(&resolved.token);
    assert_eq!(view.user_role.as_deref(), Some("internal_user"));
    assert_eq!(view.api_key.as_deref(), Some("sk-user"));
    let mut token = resolved.token;
    let fields = request_identity(&mut token);
    assert!(fields.parent_span.is_none());
}

#[tokio::test]
async fn principal_projection_warns_without_second_lookup() {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let principal = Arc::new(FailingPrincipal::new());
    let port: Arc<dyn PrincipalProjection> = Arc::<FailingPrincipal>::clone(&principal);
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .principal = port;
    let master_key = Some(SecretString::from("sk-master"));
    let authenticated = authorized(
        &state,
        master_key,
        request(
            "GET",
            "/v1/models",
            &[("authorization", "Bearer sk-master")],
            "",
        ),
    )
    .await
    .unwrap_or_else(|_| panic!("a projection failure never rejects the request"));
    assert!(principal_subject(&authenticated).is_none());
    assert_eq!(principal.calls.load(Ordering::Acquire), 1_usize);
    assert!(token_view(&extension(&authenticated)).api_key.is_some());
}

// the identity stage's validated end user must survive the final projection, as main's hand-off did
#[rstest]
#[case::with_id(&[("authorization", "Bearer sk-master"), ("x-litellm-end-user-id", "alice")], Some("alice"))]
#[case::without_id(&[("authorization", "Bearer sk-master")], None)]
#[tokio::test]
async fn principal_projection_keeps_validated_end_user(
    #[case] headers: &[(&str, &str)],
    #[case] expected: Option<&str>,
) {
    let state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let authenticated = authorized(
        &state,
        Some(SecretString::from("sk-master")),
        request("GET", "/v1/models", headers, ""),
    )
    .await
    .unwrap_or_else(|_| panic!("the master key authenticates"));
    assert_eq!(principal_end_user(&authenticated).as_deref(), expected);
}

// dev mode trusts the presented key without authenticating it, so no caller is projected
#[tokio::test]
async fn dev_mode_has_no_projected_principal() {
    let state = state_yaml("");
    let authenticated = authorized(
        &state,
        None,
        request(
            "GET",
            "/v1/models",
            &[("authorization", "Bearer sk-user")],
            "",
        ),
    )
    .await
    .unwrap_or_else(|_| panic!("without a master key the request passes"));
    assert!(principal_subject(&authenticated).is_none());
    assert_eq!(
        token_view(&extension(&authenticated)).user_role.as_deref(),
        Some("internal_user")
    );
}
