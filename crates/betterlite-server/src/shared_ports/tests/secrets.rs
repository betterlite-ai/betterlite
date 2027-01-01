use std::sync::PoisonError;
use std::time::{Duration, Instant};

use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_secret_managers::oidc::http_timeouts::OidcHttpTimeouts;
use betterlite_secret_managers::secret_lookup::ports::{
    AzureOidcError, AzureOidcTokens as _, OidcHttp as _, OidcHttpError, OidcRequest,
};

use super::support::environment;
use crate::shared_ports::secrets::azure::ProductionAzureTokens;
use crate::shared_ports::secrets::{OidcHttpClient, production_secret_lookup, transport_limits};

#[test]
fn secrets_production_lookup_has_no_manager_and_the_system_clock() {
    let lookup = production_secret_lookup(&environment(&[]));
    let manager = lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert!(manager.is_none());
    assert!(lookup.clock.unix_seconds() > 1_600_000_000);
    let started = Instant::now();
    let current = lookup.clock.now();
    assert!(current >= started);
    assert!(current <= Instant::now());
}

#[test]
fn secrets_oidc_limits_carry_both_request_timeouts() {
    let limits = transport_limits(OidcHttpTimeouts {
        connect: Duration::from_millis(7),
        read: Duration::from_millis(11),
    });
    assert_eq!(limits.connect_timeout, Duration::from_millis(7));
    assert_eq!(limits.read_timeout, Duration::from_millis(11));
}

#[tokio::test]
async fn secrets_oidc_get_sends_the_query_headers_and_timeouts() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"access_token": "token-1"}"#,
    );
    let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
    let client = OidcHttpClient {
        environment: environment(&[]),
    };
    let response = client
        .get(OidcRequest {
            url: format!("http://{}/token", serving.address),
            query: vec![("grant_type".to_owned(), "authorization_code".to_owned())],
            headers: vec![("x-ms-version".to_owned(), "2020-01-01".to_owned())],
            timeouts: OidcHttpTimeouts {
                connect: Duration::from_secs(1),
                read: Duration::from_secs(5),
            },
        })
        .await
        .expect("the GET answers");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, br#"{"access_token": "token-1"}"#.to_vec());
    let request = serving.finish().expect("the fixture request");
    assert!(
        request
            .line
            .contains("/token?grant_type=authorization_code"),
        "the query travels in the request line: {}",
        request.line
    );
    assert!(request.head.contains("x-ms-version: 2020-01-01"));
}

#[tokio::test]
async fn secrets_oidc_get_fails_past_the_read_timeout() {
    let answer = reply("200 OK", &[], "{}");
    let serving = serve(answer, Duration::from_millis(400)).expect("the fixture serves");
    let client = OidcHttpClient {
        environment: environment(&[]),
    };
    let started = Instant::now();
    let outcome = client
        .get(OidcRequest {
            url: format!("http://{}/token", serving.address),
            query: Vec::new(),
            headers: Vec::new(),
            timeouts: OidcHttpTimeouts {
                connect: Duration::from_secs(1),
                read: Duration::from_millis(50),
            },
        })
        .await;
    assert!(matches!(outcome, Err(OidcHttpError::Request { .. })));
    assert!(started.elapsed() < Duration::from_secs(2));
    let _request = serving.finish().expect("the fixture request");
}

#[tokio::test]
async fn secrets_azure_token_reports_a_missing_environment() {
    let tokens = ProductionAzureTokens {
        environment: environment(&[
            ("AZURE_CREDENTIAL", "ClientSecretCredential"),
            ("AZURE_CLIENT_ID", "client-id"),
            ("AZURE_TENANT_ID", "tenant-id"),
        ]),
    };
    let error = tokens
        .token("https://management.azure.com/.default")
        .await
        .expect_err("the client secret is absent");
    assert_eq!(error.to_string(), "Azure credentials unavailable");
    let source = match error {
        AzureOidcError::Credentials(source) => Some(source),
        AzureOidcError::Provider { .. } | AzureOidcError::Task(_) | AzureOidcError::TaskMissing => {
            None
        }
    };
    let cause = source.unwrap();
    assert!(
        cause
            .get_ref()
            .unwrap()
            .to_string()
            .contains("AZURE_CLIENT_SECRET")
    );
}
