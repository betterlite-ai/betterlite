#![cfg(test)]

use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use betterlite_bedrock::converse_call::transport::ConverseSigner as _;
use betterlite_bedrock::signing::body::Body;
use betterlite_bedrock::signing::endpoint::RequestHeaders;
use secrecy::SecretString;

use super::super::tests::execution::deployment;
use super::Gateway;

#[tokio::test]
async fn converse_signer_returns_no_headers_to_the_decoder() {
    let inputs = deployment();
    let (_, runtime, _) = inputs.bedrock().unwrap();
    let gateway = Gateway {
        client: &runtime.remote.client,
        signed: Mutex::new(None),
    };
    let token = SecretString::from("provider-secret");
    let headers = [(String::from("Cookie"), Some(String::from("caller-secret")))];
    let retained = gateway
        .sign(RequestHeaders {
            credentials: None,
            region: "us-east-1",
            extra_headers: &[],
            endpoint: "https://upstream.example/model/test/converse-stream",
            data: Body::Text("{}"),
            headers: &headers,
            api_key: Some(&token),
            configured_bearer: None,
            supports_bearer_token: true,
            now: UNIX_EPOCH,
        })
        .unwrap();
    assert!(retained.headers.is_empty());
    let outgoing = gateway.signed.into_inner().unwrap().unwrap();
    assert!(
        outgoing
            .headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("cookie") && value == "caller-secret")
    );
    assert!(
        outgoing
            .headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("authorization")
                && value == "Bearer provider-secret")
    );
}
