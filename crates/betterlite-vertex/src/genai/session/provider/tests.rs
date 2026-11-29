#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::realtime_connect::token::VertexAccessTokenSource as _;
use betterlite_http::aws_sources::SourceError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;

use super::LookupParts;
use crate::aws_federation::AwsCredentialsResolver;
use crate::credential_sources::sdk::{GoogleAuth, HttpPolicy, SystemClock};

// the AWS source the server has today: one Vertex workload identity pool source less than the SDK, so its load fails
struct UnavailableAws;

impl AwsCredentialsResolver for UnavailableAws {
    fn credentials(
        &self,
        _settings: &AwsSettings,
    ) -> impl Future<Output = Result<Credentials, CredentialError>> + Send {
        ready(Err(CredentialError::Source(SourceError::MissingProvider)))
    }
}

fn parts() -> LookupParts {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let tls = TlsPolicy {
        verification: Verification::Enabled,
        ca_file: None,
        certificate: None,
        http2: false,
        ecdh_curve: None,
        user_agent: "realtime-lookup".to_owned(),
    };
    let client = ProxiedClient::outbound_with_tls(&policy, &tls).unwrap();
    LookupParts {
        vertex: VertexSettings::default(),
        google: GoogleAuth {
            client,
            policy: HttpPolicy::default(),
        },
        clock: Arc::new(SystemClock),
        aws: Arc::new(UnavailableAws),
    }
}

#[tokio::test]
async fn the_lookup_source_answers_the_load_error_text_for_an_unreadable_credential_file() {
    let parts = parts();
    let missing = Json::Text(format!(
        "{}/fixtures/does-not-exist.json",
        env!("CARGO_MANIFEST_DIR")
    ));

    let error = parts
        .resolve(Some(&missing), None)
        .await
        .expect_err("the credential file is missing");

    assert_eq!(error.message, "the vertex credential could not be loaded");
}

#[tokio::test]
async fn the_lookup_source_refuses_a_credential_document_it_cannot_decode() {
    let parts = parts();
    let document = Json::Text(r#"{"type":"authorized_user"}"#.to_owned());

    let error = parts
        .resolve(Some(&document), Some("project-a"))
        .await
        .expect_err("the credential document is incomplete");

    assert_eq!(
        error.message,
        "vertex credentials are not a credential document"
    );
}
