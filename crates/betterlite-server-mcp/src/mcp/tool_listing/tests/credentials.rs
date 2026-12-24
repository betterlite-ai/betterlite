#![cfg(test)]
use super::super::{ListingRequest, prepare::prepare};
use super::support::{listing, record};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::credential_contracts::errors::CredResult;
use betterlite_mcp::outbound_credentials::collaborators::{
    BoxFuture, ExchangeRequest, OAuthToken, TokenExchanger,
};
use betterlite_mcp::request_context::McpContext;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Exchange(Mutex<Vec<String>>);
impl TokenExchanger for Exchange {
    fn exchange<'call>(
        &'call self,
        request: ExchangeRequest<'call>,
    ) -> BoxFuture<'call, CredResult<OAuthToken>> {
        self.0
            .lock()
            .unwrap()
            .push(request.subject_token.expose_secret().to_owned());
        Box::pin(async {
            Ok(OAuthToken {
                access_token: SecretString::from("exchanged"),
                expires_at: None,
                scopes: Vec::new(),
            })
        })
    }
    fn invalidate<'call>(&'call self, _request: ExchangeRequest<'call>) -> BoxFuture<'call, ()> {
        Box::pin(async {})
    }
}

#[rstest]
#[case::oauth(true, "oauth")]
#[case::raw(false, "raw")]
#[tokio::test]
async fn subject_reaches_exchange(#[case] oauth: bool, #[case] expected: &str) {
    let server = record(r#", "auth_type":"oauth2_token_exchange""#);
    let mut service = listing(vec![server.clone()]);
    let exchanger = Arc::new(Exchange::default());
    Arc::get_mut(&mut service.clients)
        .unwrap()
        .services
        .credentials
        .collaborators
        .token_exchanger = Arc::<Exchange>::clone(&exchanger);
    let raw = vec![("Authorization".to_owned(), SecretString::from("Bearer raw"))];
    let headers = BTreeMap::from([(
        "Authorization".to_owned(),
        SecretString::from("Bearer oauth"),
    )]);
    let mut request = ListingRequest::default();
    request.caller.raw_headers = &raw;
    request.oauth2_headers = oauth.then_some(&headers);
    let prepared = prepare(
        &service.clients,
        &server,
        &request,
        &mut McpContext::default(),
        0,
    )
    .await
    .unwrap();
    assert_eq!(*exchanger.0.lock().unwrap(), [expected]);
    assert_eq!(
        prepared.auth.prepare_request_auth().unwrap().headers["Authorization"],
        "Bearer exchanged"
    );
    let plain = record("");
    prepare(
        &service.clients,
        &plain,
        &request,
        &mut McpContext::default(),
        0,
    )
    .await
    .unwrap();
    assert_eq!(exchanger.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn stdio_environment_is_resolved() {
    let mut server = record(
        r#", "command":"npx", "args":[], "env":{"TOKEN":"${X-Token}","KEEP":"fixed","MISSING":"${X-Missing}"}"#,
    );
    server.fields.transport = MCPTransport::Stdio;
    let service = listing(vec![server.clone()]);
    let raw = vec![("x-token".to_owned(), SecretString::from("caller"))];
    let mut request = ListingRequest::default();
    request.caller.raw_headers = &raw;
    let prepared = prepare(
        &service.clients,
        &server,
        &request,
        &mut McpContext::default(),
        0,
    )
    .await
    .unwrap();
    assert_eq!(
        prepared.settings.stdio.unwrap().env.unwrap(),
        BTreeMap::from([
            ("TOKEN".to_owned(), "caller".to_owned()),
            ("KEEP".to_owned(), "fixed".to_owned()),
            ("NPM_CONFIG_CACHE".to_owned(), "/cache".to_owned()),
        ])
    );
}

#[tokio::test]
async fn user_environment_is_best_effort() {
    let server = record(
        r#", "static_headers":{"X-User":"${USER}"}, "env_vars":[{"name":"USER","scope":"user"}]"#,
    );
    let service = listing(vec![server.clone()]);
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_id".to_owned(),
        JsonData::String("alice".to_owned()),
    )])))
    .unwrap();
    let mut request = ListingRequest::default();
    request.caller.auth = Some(&auth);
    let prepared = prepare(
        &service.clients,
        &server,
        &request,
        &mut McpContext::default(),
        0,
    )
    .await
    .unwrap();
    assert_eq!(prepared.auth.auth_headers()["X-User"], "${USER}");
}
