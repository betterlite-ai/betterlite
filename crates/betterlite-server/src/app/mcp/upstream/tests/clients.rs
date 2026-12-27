#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp_user_env_vars::codec::seal_user_env_vars;
use betterlite_http::mcp_sigv4::McpSigV4Settings;
use betterlite_mcp::client::sdk_runtime::handler::ServerRequestHandlers;
use betterlite_mcp::client::sessions::negotiate::ClientCapabilities;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::request_context::legacy_callbacks::CallerCapture;
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_mcp::mcp::tool_listing::ListingRequest;
use betterlite_server_mcp::mcp::upstream_client::{
    ClientRequest, environment::EnvError, ports::CallbackFactory,
};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::OnceCell;

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for, state_in, state_over};
use crate::shared_ports::tests::support::AgentDatabase;

struct Recording(Arc<OnceCell<ClientCapabilities>>);

impl CallbackFactory for Recording {
    fn handlers(
        &self,
        caller: CallerCapture<UserAPIKeyAuth>,
        enabled: ClientCapabilities,
    ) -> ServerRequestHandlers {
        assert_eq!(caller.client_ip.as_deref(), Some("127.0.0.1"));
        self.0.set(enabled).unwrap();
        ServerRequestHandlers::default()
    }
}

#[tokio::test]
async fn forwards_caller_to_callbacks() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let upstream = mcp.upstream.as_ref().unwrap();
    let seen = Arc::new(OnceCell::new());
    let factory = Recording(Arc::clone(&seen));
    assert!(upstream.callbacks.set(Box::new(factory)).is_ok());
    let server = serde_json::from_str(
        r#"{"server_id":"docs","name":"docs","transport":"http","url":"https://docs.example.org/mcp","allow_sampling":true}"#,
    ).unwrap();
    let mut input = ListingRequest::default();
    input.caller.client_ip = Some("127.0.0.1");
    let mut request = ClientRequest {
        server: &server,
        mcp_auth_header: None,
        extra_headers: input.extra_headers,
        stdio_env: None,
        subject_token: None,
        caller: input.caller,
        protocol_override: None,
    };
    let prepared = upstream
        .clients
        .create_client(&mut request, &mut McpContext::default())
        .await
        .unwrap();
    let enabled = seen.get().unwrap();
    assert!(enabled.sampling);
    assert!(!enabled.elicitation);
    assert_eq!(prepared.settings.callbacks.capabilities(), *enabled);
}

#[tokio::test]
async fn session_inherits_only_stdio_environment() {
    let env = BTreeMap::from([
        ("PATH".to_owned(), "/bin".to_owned()),
        ("LANG".to_owned(), "C".to_owned()),
        ("TERM".to_owned(), "vt100".to_owned()),
        ("MCP_NPM_CACHE_DIR".to_owned(), "/cache".to_owned()),
        ("OPENAI_API_KEY".to_owned(), "private".to_owned()),
        ("LITELLM_MASTER_KEY".to_owned(), "private".to_owned()),
    ]);
    let state = state_in(&empty_config(), env);
    let mcp = McpState::shared(&state);
    let clients = &mcp.upstream.as_ref().unwrap().clients;
    let (_, server) = user_and_server();
    let input = ListingRequest::default();
    let mut request = ClientRequest {
        server: &server,
        mcp_auth_header: None,
        extra_headers: input.extra_headers,
        stdio_env: None,
        subject_token: None,
        caller: input.caller,
        protocol_override: None,
    };
    let prepared = clients
        .create_client(&mut request, &mut McpContext::default())
        .await
        .unwrap();
    let env_vars = &prepared.settings.environment;
    assert_eq!(env_vars, &clients.settings.environment);
    assert_eq!(env_vars["PATH"], "/bin");
    assert_eq!(env_vars["LANG"], "C");
    #[cfg(unix)]
    assert_eq!(env_vars["TERM"], "vt100");
    assert!(!env_vars.contains_key("OPENAI_API_KEY"));
    assert!(!env_vars.contains_key("LITELLM_MASTER_KEY"));
    assert!(!env_vars.contains_key("MCP_NPM_CACHE_DIR"));
    assert_eq!(prepared.settings.npm_cache_dir, "/cache");
}

#[tokio::test]
async fn creates_native_signer() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let services = &mcp.upstream.as_ref().unwrap().clients.services;
    let settings = McpSigV4Settings {
        aws_access_key_id: Some(SecretString::from("caller")),
        aws_secret_access_key: Some(SecretString::from("example")),
        aws_session_token: None,
        aws_region_name: Some("eu-west-1".to_owned()),
        aws_service_name: Some("execute-api".to_owned()),
        aws_role_name: None,
        aws_session_name: None,
    };
    let signer = services.aws.signer(settings).await.unwrap();
    assert_eq!(signer.service_name, "execute-api");
    assert_eq!(signer.region_name, "eu-west-1");
}

fn user_and_server() -> (UserAPIKeyAuth, MCPServer) {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_id".to_owned(),
        JsonData::String("amy".to_owned()),
    )])))
    .unwrap();
    let server =
        serde_json::from_str(r#"{"server_id":"docs","name":"docs","transport":"http"}"#).unwrap();
    (auth, server)
}

#[tokio::test]
async fn missing_database_is_explicit() {
    let (auth, server) = user_and_server();
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let env = &mcp.upstream.as_ref().unwrap().clients.environment;
    assert!(matches!(
        env.load_user_env(&server, Some(&auth), false).await,
        Err(EnvError::NoDatabase)
    ));
}

#[tokio::test]
async fn decrypts_user_environment() {
    let db = AgentDatabase::start().await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("test-key"));
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let vars = BTreeMap::from([("TOKEN".to_owned(), SecretString::from("orchid"))]);
    let sealed = seal_user_env_vars(&vars, mcp.tokens.credentials.cipher.as_ref()).unwrap();
    let session = db.store().session().await.unwrap();
    session.execute(
        r#"INSERT INTO "LiteLLM_MCPUserEnvVars" (id, user_id, server_id, values_b64) VALUES ('row', 'amy', 'docs', $1)"#,
        &[&sealed],
    ).await.unwrap();
    drop(session);
    let (auth, mut server) = user_and_server();
    let env = &mcp.upstream.as_ref().unwrap().clients.environment;
    let values = env
        .load_user_env(&server, Some(&auth), false)
        .await
        .unwrap();
    assert_eq!(values["TOKEN"].expose_secret(), "orchid");
    server.fields.server_id = "other".to_owned();
    assert!(
        env.load_user_env(&server, Some(&auth), false)
            .await
            .unwrap()
            .is_empty()
    );
    drop(mcp);
    drop(state);
    db.close().await;
}
