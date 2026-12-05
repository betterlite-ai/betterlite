use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_auth::central_auth_checks::exemptions::Exemption;

use crate::virtual_key_auth::ports::CustomAuth;
use crate::virtual_key_auth::stages::credential;
use crate::virtual_key_auth::tests::support::{
    CustomEcho, Gate, admission_rule, authorized, extension, no_db_exception, principal_subject,
    request, state_yaml, token_view,
};

#[rstest::rstest]
#[case::dev("", "/global/spend/reset", Exemption::NoAuthDevMode)]
#[case::master(
    "general_settings:\n  master_key: sk-master",
    "/user/auth",
    Exemption::None
)]
#[case::jwt(
    "general_settings:\n  enable_jwt_auth: true",
    "/user/auth",
    Exemption::None
)]
#[case::oauth(
    "general_settings:\n  enable_oauth2_auth: true",
    "/user/auth",
    Exemption::None
)]
#[case::proxy(
    "general_settings:\n  enable_oauth2_proxy_auth: true",
    "/user/auth",
    Exemption::None
)]
#[case::metrics(
    "general_settings:\n  master_key: sk-master\nlitellm_settings:\n  require_auth_for_metrics_endpoint: false",
    "/metrics/",
    Exemption::PublicRoute
)]
#[case::protected(
    "general_settings:\n  master_key: sk-master",
    "/metrics",
    Exemption::None
)]
#[case::public(
    "general_settings:\n  master_key: sk-master",
    "/health/liveliness",
    Exemption::PublicRoute
)]
#[case::configured_public(
    "general_settings:\n  master_key: sk-master\n  public_routes: ['/status/*']",
    "/status/ready",
    Exemption::PublicRoute
)]
#[case::unrelated_route(
    "general_settings:\n  master_key: sk-master\nlitellm_settings:\n  require_auth_for_metrics_endpoint: false",
    "/global/spend/reset",
    Exemption::None
)]
#[case::pass_through(
    "general_settings:\n  master_key: sk-master\n  pass_through_endpoints:\n    - path: /forward\n      auth: false",
    "/forward",
    Exemption::PassThroughWithoutAuth
)]
fn exemptions_follow_auth_settings(
    #[case] source: &str,
    #[case] route: &str,
    #[case] expected: Exemption,
) {
    let state = state_yaml(source);
    let (parts, _) = request("GET", route, &[], "").into_parts();
    let actual = credential(
        &state,
        &parts,
        state.config.general_settings.master_key.as_ref(),
    );
    assert_eq!(actual.0, expected);
}

#[rstest::rstest]
#[case::skip(false, Exemption::CustomAuthWithoutCommonChecks)]
#[case::check(true, Exemption::None)]
fn custom_common_checks_setting(#[case] enabled: bool, #[case] expected: Exemption) {
    let mut state = state_yaml(&format!(
        "general_settings:\n  master_key: sk-master\n  custom_auth_run_common_checks: {enabled}"
    ));
    let port: Arc<dyn CustomAuth> = Arc::new(CustomEcho { agent: None });
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.custom = Some(port);
    let (parts, _) = request("GET", "/user/auth", &[], "").into_parts();
    let actual = credential(
        &state,
        &parts,
        state.config.general_settings.master_key.as_ref(),
    );
    assert_eq!(actual.0, expected);
}

#[test]
fn carried_rule_forces_virtual_key_checks() {
    let state = state_yaml("");
    let gate = Arc::new(Gate::failing(no_db_exception()));
    let mut rule = admission_rule(Arc::clone(&state), gate);
    Arc::get_mut(&mut rule).unwrap().force_virtual_key_checks = true;
    let (mut parts, _) = request("GET", "/health/liveliness", &[], "").into_parts();
    parts.extensions.insert(rule);
    assert_eq!(credential(&state, &parts, None).0, Exemption::Forced);
}

#[tokio::test]
async fn public_request_still_runs_admission() {
    let state = state_yaml("");
    let gate = Arc::new(Gate::failing(no_db_exception()));
    let rule = admission_rule(Arc::clone(&state), Arc::clone(&gate));
    let mut req = request("GET", "/health/liveliness", &[], "");
    req.extensions_mut().insert(rule);
    authorized(&state, None, req)
        .await
        .expect_err("public requests still execute the supplied admission service");
    assert_eq!(gate.runs.load(Ordering::Acquire), 1_usize);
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
