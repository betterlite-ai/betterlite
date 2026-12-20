#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::header;
use betterlite_auth::oauth_client::document::decode_oauth_provider_document;
use betterlite_auth::oauth_client::exchange::CallbackRequest;
use betterlite_auth::oauth_client::microsoft::microsoft_sso_client;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::microsoft_group_sync::Settings as GraphSettings;
use betterlite_config::microsoft_login::{Settings as Attributes, load_microsoft_settings};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::microsoft_sso::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use crate::microsoft_group_sync::error::GraphSyncError;
use crate::microsoft_group_sync::service::GraphSync;
use crate::microsoft_group_sync::teams::SsoTeamService;
use crate::microsoft_login::error::MicrosoftLoginError;
use crate::microsoft_login::{
    LoginConfig, LoginContext, LoginResponse, finish_login, microsoft_callback,
};
use crate::team_request_contracts::create::NewTeamRequest;

use super::token;

const TENANT: &str = "12345678-1234-1234-1234-123456789abc";
const OBJECT: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

struct NoTeams;

#[async_trait]
impl SsoTeamService for NoTeams {
    fn has_database(&self) -> bool {
        false
    }
    async fn team_exists(&self, _team_id: &str) -> Result<bool, GraphSyncError> {
        panic!("membership lookup does not create teams")
    }
    async fn create_team(
        &self,
        _request: &NewTeamRequest,
        _caller: &UserAPIKeyAuth,
    ) -> Result<(), GraphSyncError> {
        panic!("membership lookup does not create teams")
    }
}

struct SeenRequest {
    path: String,
    authorization: Option<String>,
}

#[derive(Clone, Default)]
struct Peer {
    replies: Arc<Mutex<VecDeque<String>>>,
    seen: Arc<Mutex<Vec<SeenRequest>>>,
}

async fn answer(State(peer): State<Peer>, request: Request) -> String {
    let bearer = request
        .headers()
        .get(header::AUTHORIZATION)
        .map(|value| value.to_str().unwrap().to_owned());
    peer.seen.lock().unwrap().push(SeenRequest {
        path: request.uri().path().to_owned(),
        authorization: bearer,
    });
    peer.replies.lock().unwrap().pop_front().unwrap()
}

struct Fixture {
    sso: Settings,
    attributes: Attributes,
    graph: GraphSettings,
    transport: ProxiedClient,
    peer: Peer,
    _tasks: JoinSet<()>,
}

impl Fixture {
    async fn run(
        &self,
        context: &mut LoginContext,
        raw: bool,
    ) -> Result<LoginResponse, MicrosoftLoginError> {
        let graph = GraphSync {
            transport: &self.transport,
            settings: &self.graph,
            defaults: None,
            teams: &NoTeams,
        };
        let config = LoginConfig {
            sso: &self.sso,
            attributes: &self.attributes,
            client_id: "client",
            redirect_url: "https://proxy.test/callback",
        };
        microsoft_callback(
            &graph,
            &config,
            CallbackRequest {
                url: "https://proxy.test/callback?code=one",
                sso_state_cookie: None,
            },
            context,
            raw,
        )
        .await
    }
}

async fn fixture(userinfo: &str) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let peer = Peer::default();
    let jwt = token(r#"{"roles":["internal_user","proxy_admin"]}"#);
    peer.replies.lock().unwrap().extend([
        format!(
            r#"{{"access_token":"access","id_token":"{}"}}"#,
            jwt.expose_secret()
        ),
        userinfo.to_owned(),
        r#"{"value":[{"id":"team-1"},{"id":"team-1"}]}"#.to_owned(),
    ]);
    let app = Router::new().fallback(answer).with_state(peer.clone());
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    Fixture {
        sso: Settings {
            client_secret: Some(SecretString::from("secret")),
            tenant: Some(TENANT.to_owned()),
            authorization_endpoint: None,
            token_endpoint: Some(format!("{base}/token")),
            userinfo_endpoint: Some(format!("{base}/userinfo")),
        },
        attributes: load_microsoft_settings(&BTreeMap::new()),
        graph: GraphSettings {
            graph_api_base_url: base,
            service_principal_id: None,
            default_team_params: None,
        },
        transport: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        peer,
        _tasks: tasks,
    }
}

#[rstest]
#[case::secret_first(false, "MICROSOFT_CLIENT_SECRET")]
#[case::tenant_second(true, "MICROSOFT_TENANT")]
#[tokio::test]
async fn missing_settings_order(#[case] secret_present: bool, #[case] param: &str) {
    let mut fixture = fixture("{}").await;
    fixture.sso.tenant = None;
    if !secret_present {
        fixture.sso.client_secret = None;
    }
    let error = fixture
        .run(&mut LoginContext::default(), false)
        .await
        .unwrap_err();
    let response = error.response();
    assert_eq!(response.status, 500);
    assert_eq!(response.error_type, ProxyErrorTypes::AuthError);
    assert_eq!(response.param, Some(param));
    assert_eq!(response.code, "500");
    assert!(fixture.peer.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn empty_tenant_reaches_common_and_exchange() {
    let mut fixture = fixture(r#"{"mail":"USER@EXAMPLE.COM"}"#).await;
    fixture.sso.tenant = Some(String::new());
    let client =
        microsoft_sso_client(&fixture.sso, "client", "https://proxy.test/callback").unwrap();
    assert_eq!(client.tenant, "common");
    let mut context = LoginContext::default();
    let LoginResponse::Converted(identity) = fixture.run(&mut context, false).await.unwrap() else {
        panic!("converted identity")
    };
    assert_eq!(identity.email.as_deref(), Some("user@example.com"));
    assert_eq!(identity.team_ids, ["team-1", "team-1"]);
    assert_eq!(identity.user_role, Some(UserRole::ProxyAdmin));
    assert!(context.interactive_subject.is_none());
    let seen = fixture.peer.seen.lock().unwrap();
    assert_eq!(
        seen.iter()
            .map(|request| request.path.as_str())
            .collect::<Vec<_>>(),
        ["/token", "/userinfo", "/me/memberOf"]
    );
    assert_eq!(seen[2].authorization.as_deref(), Some("Bearer access"));
}

#[tokio::test]
async fn graph_precedes_failed_conversion() {
    let fixture = fixture(r#"{"givenName":42}"#).await;
    let error = fixture
        .run(&mut LoginContext::default(), false)
        .await
        .unwrap_err();
    assert!(matches!(error, MicrosoftLoginError::ProfileField { .. }));
    let response = error.response();
    assert_eq!(
        (
            response.status,
            response.code,
            response.param,
            response.error_type
        ),
        (
            503,
            "503",
            Some("userinfo"),
            ProxyErrorTypes::AuthProviderUnavailable
        )
    );
    assert_eq!(fixture.peer.seen.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn raw_keeps_userinfo_and_adds_roles_and_groups() {
    let fixture = fixture(
        r#"{"givenName":42,"extension":"kept","app_roles":"old","graph_api_user_groups":"old"}"#,
    )
    .await;
    let mut context = LoginContext::default();
    let LoginResponse::Raw(userinfo) = fixture.run(&mut context, true).await.unwrap() else {
        panic!("raw userinfo")
    };
    assert_eq!(
        userinfo.fields.get("extension"),
        Some(&JsonValue::Text("kept".to_owned()))
    );
    assert_eq!(
        userinfo.fields.get("givenName"),
        Some(&serde_json::from_str::<JsonValue>("42").unwrap())
    );
    assert_eq!(
        userinfo.fields.get("app_roles"),
        Some(&serde_json::from_str::<JsonValue>(r#"["internal_user","proxy_admin"]"#).unwrap())
    );
    assert_eq!(
        userinfo.fields.get("graph_api_user_groups"),
        Some(&serde_json::from_str::<JsonValue>(r#"["team-1","team-1"]"#).unwrap())
    );
    assert!(context.interactive_subject.is_none());
}

#[rstest]
#[case::ordinary(false, Some(OBJECT))]
#[case::raw(true, None)]
fn only_ordinary_login_captures_subject(#[case] raw: bool, #[case] expected: Option<&str>) {
    let settings = Settings {
        client_secret: None,
        tenant: Some(TENANT.to_owned()),
        authorization_endpoint: None,
        token_endpoint: None,
        userinfo_endpoint: None,
    };
    let mut attributes = load_microsoft_settings(&BTreeMap::new());
    attributes.user_id = "custom_id".to_owned();
    let config = LoginConfig {
        sso: &settings,
        attributes: &attributes,
        client_id: "client",
        redirect_url: "https://proxy.test/callback",
    };
    let userinfo = decode_oauth_provider_document(
        format!(r#"{{"id":"{OBJECT}","custom_id":"profile-id"}}"#).as_bytes(),
    )
    .unwrap();
    let mut context = LoginContext::default();
    let response = finish_login(
        &config,
        userinfo,
        Vec::new(),
        Vec::new(),
        (&mut context, raw),
    )
    .unwrap();
    assert_eq!(
        context
            .interactive_subject
            .as_ref()
            .map(|subject| subject.oid.as_str()),
        expected
    );
    if let Some(subject) = context.interactive_subject {
        assert_eq!(subject.oid, OBJECT);
        assert_eq!(subject.tenant_id, TENANT);
        assert_eq!(
            subject.issuer,
            format!("https://login.microsoftonline.com/{TENANT}/v2.0")
        );
    }
    if let LoginResponse::Converted(identity) = response {
        assert_eq!(identity.id.as_deref(), Some("profile-id"));
    }
}

#[rstest]
#[case::authorization([Some("custom"), None, None])]
#[case::token([None, Some("custom"), None])]
#[case::userinfo([None, None, Some("custom")])]
fn endpoint_overrides_prevent_enrollment(#[case] endpoints: [Option<&str>; 3]) {
    let [authorization, token, userinfo] = endpoints;
    let settings = Settings {
        client_secret: None,
        tenant: Some(TENANT.to_owned()),
        authorization_endpoint: authorization.map(str::to_owned),
        token_endpoint: token.map(str::to_owned),
        userinfo_endpoint: userinfo.map(str::to_owned),
    };
    let attributes = load_microsoft_settings(&BTreeMap::new());
    let config = LoginConfig {
        sso: &settings,
        attributes: &attributes,
        client_id: "client",
        redirect_url: "https://proxy.test/callback",
    };
    let document =
        decode_oauth_provider_document(format!(r#"{{"id":"{OBJECT}"}}"#).as_bytes()).unwrap();
    let mut context = LoginContext::default();
    finish_login(
        &config,
        document,
        Vec::new(),
        Vec::new(),
        (&mut context, false),
    )
    .unwrap();
    assert!(context.interactive_subject.is_none());
}

#[tokio::test]
async fn exchange_errors_keep_their_response() {
    let mut fixture = fixture("{}").await;
    fixture.sso.token_endpoint = Some("invalid URL".to_owned());
    let error = fixture
        .run(&mut LoginContext::default(), false)
        .await
        .unwrap_err();
    let MicrosoftLoginError::Exchange(source) = &error else {
        panic!("OAuth exchange error")
    };
    let response = error.response();
    let original = source.response();
    assert_eq!(
        (
            response.status,
            response.param,
            response.code,
            response.error_type
        ),
        (
            original.status,
            original.param,
            original.code,
            original.error_type
        )
    );
    assert!(fixture.peer.seen.lock().unwrap().is_empty());
}
