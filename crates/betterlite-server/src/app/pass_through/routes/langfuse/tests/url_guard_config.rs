use betterlite_config::tls::Verification;
use betterlite_http::user_url::error::{SsrfError, UserUrlError};
use betterlite_server_passthrough::langfuse_passthrough::UrlGuardPort as _;
use rstest::rstest;

use super::{PRIVATE_ADDRESS, PUBLIC_ADDRESS, guard};

const ALLOWED_INTERNAL: &str = "litellm_settings:\n  user_url_allowed_hosts: [langfuse.internal]\n";
const INGESTION: &str = "http://langfuse.internal/api/public/ingestion";

#[tokio::test]
async fn allowed_hosts_let_an_internal_host_through() {
    let checked = guard(ALLOWED_INTERNAL, &Verification::Enabled, PRIVATE_ADDRESS)
        .validate_url(INGESTION)
        .await
        .unwrap();

    assert_eq!(
        checked,
        (
            "http://10.0.0.5/api/public/ingestion".to_owned(),
            "langfuse.internal".to_owned()
        )
    );
}

#[tokio::test]
async fn the_default_config_blocks_the_internal_host() {
    let failure = guard("{}", &Verification::Enabled, PRIVATE_ADDRESS)
        .validate_url(INGESTION)
        .await
        .unwrap_err();

    assert!(matches!(
        failure,
        UserUrlError::Ssrf(SsrfError::BlockedAddress { address }) if address == PRIVATE_ADDRESS
    ));
}

// ssl_verify false lets LiteLLM pin the IP for https too, since no certificate binds the connection to the hostname
#[rstest]
#[case::verified(Verification::Enabled, "https://langfuse.example/api/public/projects")]
#[case::unverified(Verification::Disabled, "https://93.184.216.34/api/public/projects")]
#[tokio::test]
async fn https_keeps_its_hostname_only_while_verification_is_on(
    #[case] verification: Verification,
    #[case] expected: &str,
) {
    let (url, host_header) = guard("{}", &verification, PUBLIC_ADDRESS)
        .validate_url("https://langfuse.example/api/public/projects")
        .await
        .unwrap();

    assert_eq!(url, expected);
    assert_eq!(host_header, "langfuse.example");
}
