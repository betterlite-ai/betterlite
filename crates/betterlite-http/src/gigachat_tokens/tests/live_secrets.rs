use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::SecretString;

use crate::gigachat_tokens::authenticator::GigachatAuthenticator;
use crate::gigachat_tokens::request::GigachatTokenRequest;
use crate::gigachat_tokens::runtime::SystemRuntime;
use crate::gigachat_tokens::tests::support;
use crate::gigachat_tokens::tokens::GigachatTokens as _;

const TOKEN_REPLY: &str = "{\"tok\":\"fetched-token\",\"exp\":4102444800000}";

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let reader = Arc::new(RecordingReader::default());
    for (name, value) in answers {
        reader
            .answers
            .lock()
            .unwrap()
            .insert((*name).to_owned(), (*value).to_owned());
    }
    reader
}

fn reads(reader: &RecordingReader) -> Vec<String> {
    reader.reads.lock().unwrap().clone()
}

fn live(reader: &Arc<RecordingReader>, hosted: &[&str], map: &[(&str, &str)]) -> LiveSecrets {
    let hosted_keys: Vec<String> = hosted.iter().map(|name| (*name).to_owned()).collect();
    live_with_reader(
        Arc::clone(reader),
        Some(hosted_keys),
        support::environment(map),
    )
}

fn authenticator(secrets: LiveSecrets) -> GigachatAuthenticator<SystemRuntime> {
    GigachatAuthenticator::new(secrets, support::client(), SystemRuntime)
}

fn request(auth_url: &str) -> GigachatTokenRequest {
    GigachatTokenRequest {
        access_token: None,
        credentials: None,
        scope: None,
        auth_url: Some(auth_url.to_owned()),
    }
}

#[tokio::test]
async fn live_manager_token_is_returned_without_an_oauth_request() {
    let server = support::Server::start().await;
    let recording = reader(&[("GIGACHAT_ACCESS_TOKEN", "vault-token")]);
    let auth = authenticator(live(&recording, &["GIGACHAT_ACCESS_TOKEN"], &[]));

    let token = auth
        .access_token(&request(&server.url))
        .await
        .expect("the manager's token is returned");

    assert_eq!(support::text(&token), "vault-token");
    assert!(server.requests().is_empty());
    assert_eq!(reads(&recording), ["GIGACHAT_ACCESS_TOKEN"]);
}

#[tokio::test]
async fn live_manager_credentials_reach_the_oauth_request() {
    let server = support::Server::start().await;
    server.answer(200, TOKEN_REPLY);
    let recording = reader(&[("GIGACHAT_CREDENTIALS", "vault-credential")]);
    let auth = authenticator(live(&recording, &["GIGACHAT_CREDENTIALS"], &[]));

    let token = auth
        .access_token(&request(&server.url))
        .await
        .expect("the manager's credentials fetch a token");

    assert_eq!(support::text(&token), "fetched-token");
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        "Basic vault-credential"
    );
}

#[tokio::test]
async fn live_changed_manager_token_reaches_the_next_call() {
    let server = support::Server::start().await;
    let recording = reader(&[("GIGACHAT_ACCESS_TOKEN", "first-token")]);
    let auth = authenticator(live(&recording, &["GIGACHAT_ACCESS_TOKEN"], &[]));

    let first = auth
        .access_token(&request(&server.url))
        .await
        .expect("the first token");
    recording.answers.lock().unwrap().insert(
        String::from("GIGACHAT_ACCESS_TOKEN"),
        String::from("rotated-token"),
    );
    let second = auth
        .access_token(&request(&server.url))
        .await
        .expect("the rotated token");

    assert_eq!(support::text(&first), "first-token");
    assert_eq!(support::text(&second), "rotated-token");
}

#[tokio::test]
async fn live_scope_and_auth_url_in_the_map_are_never_asked_of_the_manager() {
    let server = support::Server::start().await;
    server.answer(200, TOKEN_REPLY);
    let recording = reader(&[("GIGACHAT_CREDENTIALS", "vault-credential")]);
    let auth_url = format!("{}/map-oauth", server.url);
    let auth = authenticator(live(
        &recording,
        &["GIGACHAT_ACCESS_TOKEN", "GIGACHAT_CREDENTIALS"],
        &[
            ("GIGACHAT_AUTH_URL", auth_url.as_str()),
            ("GIGACHAT_SCOPE", "GIGACHAT_API_CORP"),
        ],
    ));

    auth.access_token(&GigachatTokenRequest::default())
        .await
        .expect("the map's auth URL answers");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/map-oauth");
    assert_eq!(requests[0].body, "scope=GIGACHAT_API_CORP");
    assert_eq!(
        reads(&recording),
        ["GIGACHAT_ACCESS_TOKEN", "GIGACHAT_CREDENTIALS"]
    );
}

#[tokio::test]
async fn live_passed_token_asks_nothing_and_set_credentials_skip_the_api_key() {
    let server = support::Server::start().await;
    server.answer(200, TOKEN_REPLY);
    let recording = reader(&[
        ("GIGACHAT_CREDENTIALS", "vault-credential"),
        ("GIGACHAT_API_KEY", "vault-api-key"),
    ]);
    let auth = authenticator(live(
        &recording,
        &[
            "GIGACHAT_ACCESS_TOKEN",
            "GIGACHAT_CREDENTIALS",
            "GIGACHAT_API_KEY",
        ],
        &[],
    ));
    let mut passed = request(&server.url);
    passed.access_token = Some(SecretString::from("request-token"));

    let token = auth
        .access_token(&passed)
        .await
        .expect("the request token is returned");
    assert_eq!(support::text(&token), "request-token");
    assert!(reads(&recording).is_empty());

    auth.access_token(&request(&server.url))
        .await
        .expect("the manager's credentials fetch a token");
    assert_eq!(
        reads(&recording),
        ["GIGACHAT_ACCESS_TOKEN", "GIGACHAT_CREDENTIALS"]
    );
    assert_eq!(
        server.requests()[0].header("authorization"),
        "Basic vault-credential"
    );
}

#[tokio::test]
async fn live_token_written_into_the_map_after_the_build_is_returned() {
    let server = support::Server::start().await;
    let secrets = support::secrets(&[]);
    let environment = Arc::clone(&secrets.environment);
    let auth = authenticator(secrets);
    environment.lock().await.insert(
        String::from("GIGACHAT_ACCESS_TOKEN"),
        String::from("overlay-token"),
    );

    let token = auth
        .access_token(&request(&server.url))
        .await
        .expect("the overlay's token is returned");

    assert_eq!(support::text(&token), "overlay-token");
    assert!(server.requests().is_empty());
}
