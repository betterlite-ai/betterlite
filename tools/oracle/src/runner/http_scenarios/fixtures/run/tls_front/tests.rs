#![cfg(test)]

use std::io::ErrorKind;
use std::sync::Arc;

use rstest::rstest;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use super::TlsFront;
use betterlite_oracle_runner::case::UpstreamAnswer;
use betterlite_oracle_runner::mock::MockProvider;
use betterlite_oracle_runner::routing_mock_scripts::MockScript;

// the mock answers this path without a scripted reply
const MODELS_REQUEST: &[u8] =
    b"GET /v1/models HTTP/1.1\r\nhost: 127.0.0.1\r\nconnection: close\r\n\r\n";
const MODELS_REPLY: &str = r#"{"object":"list","data":[]}"#;

#[rstest]
#[case::trusted_ca(true)]
#[case::unknown_ca(false)]
#[tokio::test]
async fn tls_front_serves_the_mock_to_a_client_that_trusts_its_ca(#[case] trust: bool) {
    let answers: Vec<UpstreamAnswer> = Vec::new();
    let provider = MockProvider::start(MockScript::try_from(answers.as_slice()).unwrap()).unwrap();
    let front = TlsFront::start(provider.address).unwrap();
    let mut roots = RootCertStore::empty();
    if trust {
        let authority = CertificateDer::from_pem_file(front.ca_path().unwrap()).unwrap();
        roots.add(authority).unwrap();
    }
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let address = front.base_url.strip_prefix("https://").unwrap();
    let stream = TcpStream::connect(address).await.unwrap();
    let connected = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from("127.0.0.1").unwrap(), stream)
        .await;
    if !trust {
        assert_eq!(connected.unwrap_err().kind(), ErrorKind::InvalidData);
        return;
    }
    let mut tls = connected.unwrap();
    tls.write_all(MODELS_REQUEST).await.unwrap();
    let mut reply = Vec::new();
    tls.read_to_end(&mut reply).await.unwrap();
    let text = String::from_utf8(reply).unwrap();
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(text.ends_with(MODELS_REPLY), "{text}");
}
