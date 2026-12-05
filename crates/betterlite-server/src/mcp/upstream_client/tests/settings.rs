#![cfg(test)]

use super::support::{clients, record, request};
use crate::mcp::upstream_client::ports::AwsSigner;
use betterlite_db::mcp_stored_contracts::MCPUpstreamProtocol;
use betterlite_guardrails::mcp_jwt_signer::{JwtSigner, signer_settings::SignerOptions};
use betterlite_http::mcp_sigv4::{McpSigV4Auth, McpSigV4Settings, error::McpSigV4Error};
use betterlite_http::proxy::base_builder;
use betterlite_mcp::client::sessions::negotiate::{LegacyVersion, ProtocolVersion};
use betterlite_mcp::outbound_credentials::collaborators::BoxFuture;
use betterlite_mcp::request_context::McpContext;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn jwt_signer_reads_the_slot_after_replacement() {
    let manager = clients(&record(""));
    assert!(manager.jwt_signer().is_none());
    let first = Arc::new(
        JwtSigner::new(
            &SignerOptions::default(),
            &BTreeMap::<String, String>::new(),
            base_builder().build().unwrap(),
        )
        .unwrap(),
    );
    manager.services.signer.set(Arc::clone(&first));
    assert!(Arc::ptr_eq(&manager.jwt_signer().unwrap(), &first));
    let replacement = Arc::new(
        JwtSigner::new(
            &SignerOptions::default(),
            &BTreeMap::<String, String>::new(),
            base_builder().build().unwrap(),
        )
        .unwrap(),
    );
    manager.services.signer.set(Arc::clone(&replacement));
    assert!(Arc::ptr_eq(&manager.jwt_signer().unwrap(), &replacement));
}

#[rstest]
#[case(None, ProtocolVersion::Auto)]
#[case(Some(MCPUpstreamProtocol::Auto), ProtocolVersion::Auto)]
#[case(
    Some(MCPUpstreamProtocol::Nov2024),
    ProtocolVersion::Legacy(LegacyVersion::Nov2024)
)]
#[case(
    Some(MCPUpstreamProtocol::Mar2025),
    ProtocolVersion::Legacy(LegacyVersion::Mar2025)
)]
#[case(
    Some(MCPUpstreamProtocol::Jun2025),
    ProtocolVersion::Legacy(LegacyVersion::Jun2025)
)]
#[case(
    Some(MCPUpstreamProtocol::Nov2025),
    ProtocolVersion::Legacy(LegacyVersion::Nov2025)
)]
#[tokio::test]
async fn protocol_and_session_defaults(
    #[case] version: Option<MCPUpstreamProtocol>,
    #[case] expected: ProtocolVersion,
) {
    let server = record("");
    let mut manager = clients(&server);
    manager
        .settings
        .environment
        .insert("MARKER".to_owned(), "value".to_owned());
    manager.settings.tls.http2 = true;
    let mut input = request(&server);
    input.protocol_override = version;
    let prepared = manager
        .create_client(&mut input, &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(prepared.settings.protocol_version, expected);
    assert_eq!(
        prepared.settings.environment.get("MARKER").unwrap(),
        "value"
    );
    assert!(prepared.settings.tls.http2);
    assert!(prepared.settings.stdio.is_none());
    assert_eq!(prepared.auth.timeout, Duration::from_secs(60));
}

#[rstest]
#[case(0.0, Some(Duration::ZERO))]
#[case(-1.0, None)]
#[tokio::test]
async fn timeout_preserves_zero_and_rejects_negative(
    #[case] timeout: f64,
    #[case] expected: Option<Duration>,
) {
    let mut server = record("");
    server.fields.timeout = Some(timeout);
    let manager = clients(&server);
    let result = manager
        .create_client(&mut request(&server), &mut McpContext::default())
        .await;
    if let Some(duration) = expected {
        assert_eq!(result.unwrap().auth.timeout, duration);
    } else {
        assert_eq!(result.err().unwrap().response().status_code, 400);
    }
}

struct CaptureAws(Arc<Mutex<Option<McpSigV4Settings>>>);
impl AwsSigner for CaptureAws {
    fn signer(
        &self,
        settings: McpSigV4Settings,
    ) -> BoxFuture<'_, Result<McpSigV4Auth, McpSigV4Error>> {
        self.0.lock().unwrap().replace(settings);
        Box::pin(async { Err(McpSigV4Error::NoCredentials) })
    }
}
#[tokio::test]
async fn aws_receives_all_record_settings() {
    let server = record(
        r#","auth_type":"aws_sigv4","aws_access_key_id":"access","aws_secret_access_key":"secret","aws_session_token":"session","aws_region_name":"region","aws_service_name":"service","aws_role_name":"role","aws_session_name":"name""#,
    );
    let captured = Arc::new(Mutex::new(None));
    let mut manager = clients(&server);
    manager.services.aws = Box::new(CaptureAws(Arc::clone(&captured)));
    assert_eq!(
        manager
            .create_client(&mut request(&server), &mut McpContext::default())
            .await
            .err()
            .unwrap()
            .response()
            .status_code,
        500
    );
    let settings = captured.lock().unwrap().take().unwrap();
    assert_eq!(
        settings.aws_access_key_id.unwrap().expose_secret(),
        "access"
    );
    assert_eq!(
        settings.aws_secret_access_key.unwrap().expose_secret(),
        "secret"
    );
    assert_eq!(
        settings.aws_session_token.unwrap().expose_secret(),
        "session"
    );
    assert_eq!(settings.aws_region_name.as_deref(), Some("region"));
    assert_eq!(settings.aws_service_name.as_deref(), Some("service"));
    assert_eq!(settings.aws_role_name.as_deref(), Some("role"));
    assert_eq!(settings.aws_session_name.as_deref(), Some("name"));
}
