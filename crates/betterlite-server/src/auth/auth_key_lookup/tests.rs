#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_auth::auth_identity::records::{
    EndUserIdentity, OrganizationIdentity, ProjectIdentity, TeamIdentity, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role, TeamRole};
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator, KeyLookupOutcome};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use crate::auth::auth_identity::{AuthBackend, AuthContext, INSTALLED_STAGES, dispatch};
use crate::auth::{resolver_for, stage_input};
use crate::auth_context::testing::MASTER_TEXT;
pub(crate) use crate::auth_context::testing::master_caller;
use crate::key_headers::parse_key_header;
use crate::management_admins::scope::AdminCaller;
use crate::routes;
use crate::routes::tests::state_for;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};

use super::{KeyLookupStageInput, Slot};

const CHAT_ROUTE: &str = "/v1/chat/completions";
const COMPLIANCE_ROUTE: &str = "/compliance/eu-ai-act";
const PRESENTED: &str = "sk-virtual-key";
const HASHED_KEY: &str = "hashed-key";

#[derive(Clone, Copy)]
enum Answer {
    Missing,
    Outage,
}

struct ScriptedAuthenticator {
    answer: Answer,
    calls: Mutex<Vec<String>>,
}

impl ScriptedAuthenticator {
    fn new(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("the calls lock").clone()
    }
}

#[async_trait]
impl KeyAuthenticator for ScriptedAuthenticator {
    async fn authenticate(&self, presented: &str) -> Result<KeyLookupOutcome, KeyLookupError> {
        self.calls
            .lock()
            .expect("the calls lock")
            .push(presented.to_owned());
        match self.answer {
            Answer::Missing => Err(KeyLookupError::MissingKey {
                key: "hashed-virtual-key".to_owned(),
            }),
            Answer::Outage => Err(KeyLookupError::Lookup(DbLookupError::Database(DbError {
                error_type: ErrorType::Connect,
                message: "Can't reach database server at localhost:5432".to_owned(),
                code: None,
                meta_code: None,
                traceback_modules: Vec::new(),
                cause: None,
            }))),
        }
    }
}

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: secret-master-key\n")
    .expect("the test config loads")
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>) -> &'static str {
    reached.store(true, Ordering::Release);
    "reached"
}

fn application(config: &Config, authenticator: Arc<dyn KeyAuthenticator>) -> Router {
    routes::router(
        state_for(config),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(CHAT_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(authenticator))
}

async fn run_request(authenticator: Arc<dyn KeyAuthenticator>) -> (StatusCode, String, bool) {
    let reached = Arc::new(AtomicBool::new(false));
    let mut request = Request::builder()
        .method("POST")
        .uri(CHAT_ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {PRESENTED}"))
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(Arc::clone(&reached));
    let response = application(&config(), authenticator)
        .oneshot(request)
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    (status, text, reached.load(Ordering::Acquire))
}

#[test]
fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::AuthKeyLookup));
    let state = state_for(&config());
    assert!(Slot::composed(&state.auth_key_lookup).is_none());
}

#[tokio::test]
async fn failure_stops_downstream() {
    let missing = ScriptedAuthenticator::new(Answer::Missing);
    let missing_authenticator = Arc::clone(&missing);
    let (status, body, reached) = run_request(missing_authenticator).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body.contains("\"type\":\"token_not_found_in_db\""),
        "{body}"
    );
    assert!(body.contains("\"param\":\"key\""), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
    assert!(!reached);
    assert_eq!(missing.calls(), vec![PRESENTED.to_owned()]);

    let outage = ScriptedAuthenticator::new(Answer::Outage);
    let outage_authenticator = Arc::clone(&outage);
    let (outage_status, outage_body, outage_reached) = run_request(outage_authenticator).await;
    assert_eq!(outage_status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        outage_body.contains("\"type\":\"no_db_connection\""),
        "{outage_body}"
    );
    assert!(outage_body.contains("\"code\":\"503\""), "{outage_body}");
    assert!(!outage_reached);
    assert_eq!(outage.calls(), vec![PRESENTED.to_owned()]);
}

// The compliance router merges after the state extension layer, so only the middleware's own copy can match it.
#[tokio::test]
async fn master_key_is_compared_outside_the_state_layer() {
    let application = application(&config(), ScriptedAuthenticator::new(Answer::Missing));
    let accepted = application
        .clone()
        .oneshot(compliance_request("secret-master-key"))
        .await
        .expect("the request reaches the router");
    assert_eq!(accepted.status(), StatusCode::OK);
    let refused = application
        .oneshot(compliance_request("not-the-master-key"))
        .await
        .expect("the request reaches the router");
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
}

fn compliance_request(key: &str) -> Request<Body> {
    Request::post(COMPLIANCE_ROUTE)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::from(
            r#"{"request_id":"r","user_id":"u","model":"m","timestamp":"t"}"#,
        ))
        .expect("the request builds")
}

#[test]
fn key_header_prefixes() {
    let litellm = parse_key_header("x-litellm-api-key", b"Bearer sk-litellm")
        .map(|key| key.expose_secret().to_owned());
    assert_eq!(litellm, Some("sk-litellm".to_owned()));
    let authorization =
        parse_key_header(header::AUTHORIZATION.as_str(), b"Bearer sk-authorization")
            .map(|key| key.expose_secret().to_owned());
    assert_eq!(authorization, Some("sk-authorization".to_owned()));
}

#[test]
fn stage_input_debug_redacts_keys() {
    let input = KeyLookupStageInput {
        presented: Some(SecretString::from("sk-presented-secret".to_owned())),
        authenticator: None,
        master_key: Some(SecretString::from("master-key-secret".to_owned())),
        state: None,
        route: "/v1/chat/completions".to_owned(),
    };
    let text = format!("{input:?}");
    assert!(text.contains("presented: true"));
    assert!(!text.contains("sk-presented-secret"));
    assert!(!text.contains("master-key-secret"));
}

#[test]
fn authenticated_stage_forwarding() {
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let Ok(Some(context)) = super::master_key_context(Some(&master), &master) else {
        panic!("matching master key authenticates");
    };
    let input = super::StageInput::Authenticated(Box::new(context));
    let Ok(forwarded) = dispatch(AuthBackend::MasterKey, &input, &master) else {
        panic!("master stage forwards the authenticated key");
    };
    assert_eq!(forwarded.principal.subject, "master_key");
    dispatch(AuthBackend::AuthRequestPolicy, &input, &master).unwrap_err();
    let raw = super::StageInput::MasterKey(Some(master.clone()));
    dispatch(AuthBackend::AuthKeyLookup, &raw, &master).unwrap_err();
}

#[rstest::rstest]
#[case::empty("")]
#[case::wrong("other")]
fn master_stage_denials(#[case] value: &str) {
    let input = super::StageInput::MasterKey(Some(SecretString::from(value.to_owned())));
    let master = SecretString::from("master".to_owned());
    let Err(super::StageFailure::Authentication(failure)) =
        dispatch(AuthBackend::MasterKey, &input, &master)
    else {
        panic!("bad master credential is refused");
    };
    if value.is_empty() {
        assert!(matches!(*failure, super::AuthenticationFailure::Missing));
    } else {
        assert!(matches!(*failure, super::AuthenticationFailure::Invalid));
    }
}

#[test]
fn virtual_key_context_fields() {
    let fields = serde_json::from_str(r#"{"key_name":"key-name","user_id":"live-user","team_id":"live-team","team_alias":"Live","user_role":"proxy_admin"}"#).unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let context = super::key_context(&KeyLookupOutcome {
        auth,
        hashed_token: "hash".to_owned(),
    });
    assert_eq!(context.principal.subject, "live-user");
    assert_eq!(context.principal.teams[0].id, "live-team");
    assert_eq!(context.principal.teams[0].name.as_deref(), Some("Live"));
    assert_eq!(
        context.principal.credential_ref.token_id.as_deref(),
        Some("hash")
    );
    assert!(context.principal.source_key.0.is_some());
}

#[test]
fn master_input_before_lookup() {
    let request = Request::builder()
        .header(header::AUTHORIZATION, "Bearer master")
        .body(Body::empty())
        .unwrap();
    let resolver = resolver_for(&request);
    let Ok(super::StageInput::MasterKey(Some(key))) =
        stage_input(AuthBackend::MasterKey, &request, None, &resolver, None)
    else {
        panic!("the master stage extracts an unprocessed credential");
    };
    assert_eq!(key.expose_secret(), "master");
}

pub(crate) fn caller_through_key_stage(fields: &str) -> AuthContext {
    let decoded: BTreeMap<String, JsonData> =
        serde_json::from_str(fields).expect("the key fields are a JSON object");
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the key fixture builds");
    super::key_context(&KeyLookupOutcome {
        auth,
        hashed_token: HASHED_KEY.to_owned(),
    })
}

#[test]
fn key_context_fills_the_key_user() {
    let principal = caller_through_key_stage(
        r#"{"key_name":"key-name","key_alias":"alias-1","user_id":"u1","user_email":"u1@example.com","team_id":"t1"}"#,
    )
    .principal;
    assert_eq!(
        principal.user,
        Some(UserIdentity {
            id: "u1".to_owned(),
            external_id: None,
            user_name: None,
            email: Some("u1@example.com".to_owned()),
            display_name: None,
        })
    );
    assert_eq!(principal.subject, "u1");
    assert_eq!(principal.principal_type, PrincipalType::Human);
    assert_eq!(principal.auth_method, AuthMethod::ApiKey);
    assert!(principal.issuer.is_none());
    assert!(principal.scopes.is_empty());
    assert_eq!(principal.credential_ref.key_id, None);
    assert_eq!(
        principal.credential_ref.token_id.as_deref(),
        Some(HASHED_KEY)
    );
    assert_eq!(principal.teams.len(), 1);
    assert_eq!(principal.teams[0].id, "t1");
}

#[test]
fn key_context_fills_an_empty_user_id() {
    let principal = caller_through_key_stage(r#"{"user_id":""}"#).principal;
    assert_eq!(
        principal.user.as_ref().map(|user| user.id.as_str()),
        Some("")
    );
    assert_eq!(principal.principal_type, PrincipalType::ServiceAccount);
    assert_eq!(principal.subject, HASHED_KEY);
}

#[test]
fn key_context_leaves_a_userless_key_without_a_user() {
    let principal =
        caller_through_key_stage(r#"{"key_name":"svc","key_alias":"svc-alias","team_id":"t1"}"#)
            .principal;
    assert_eq!(principal.user, None);
    assert_eq!(principal.subject, "svc-alias");
    assert_eq!(principal.principal_type, PrincipalType::ServiceAccount);
}

#[test]
fn key_context_takes_the_key_organization_project_and_end_user() {
    let principal = caller_through_key_stage(
        r#"{"org_id":"o1","organization_alias":"Org","project_id":"p1","project_alias":"Project","end_user_id":"e1"}"#,
    )
    .principal;
    assert_eq!(
        principal.organization,
        Some(OrganizationIdentity {
            id: "o1".to_owned(),
            name: Some("Org".to_owned()),
        })
    );
    assert_eq!(
        principal.project,
        Some(ProjectIdentity {
            id: "p1".to_owned(),
            name: Some("Project".to_owned()),
        })
    );
    assert_eq!(
        principal.end_user,
        Some(EndUserIdentity {
            id: "e1".to_owned(),
        })
    );
}

#[test]
fn key_context_takes_the_team_role_from_the_team_member_row() {
    let principal = caller_through_key_stage(
        r#"{"team_id":"t1","team_alias":"Team","team_member":{"user_id":"u1","role":"admin"}}"#,
    )
    .principal;
    assert_eq!(
        principal.teams,
        vec![TeamIdentity {
            id: "t1".to_owned(),
            name: Some("Team".to_owned()),
            role: TeamRole::Admin,
        }]
    );
}

#[test]
fn empty_master_credential_is_refused() {
    let empty = SecretString::from(String::new());
    let master = SecretString::from(MASTER_TEXT.to_owned());
    assert!(matches!(
        super::master_key_context(Some(&empty), &master),
        Ok(None)
    ));
    assert!(matches!(
        super::master_key_context(Some(&empty), &empty),
        Ok(None)
    ));
}

#[test]
fn master_key_context_carries_the_master_key_record() {
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let Ok(Some(context)) = super::master_key_context(Some(&master), &master) else {
        panic!("the matching master key authenticates");
    };
    let principal = context.principal;
    assert_eq!(principal.subject, "master_key");
    assert_eq!(
        principal.user.as_ref().map(|user| user.id.as_str()),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
    assert_eq!(principal.roles, vec![Role::PlatformAdmin]);
    assert_eq!(principal.principal_type, PrincipalType::Human);
    assert_eq!(principal.credential_ref.key_id, None);
    assert_eq!(
        principal.credential_ref.token_id.as_deref(),
        Some("litellm_proxy_master_key")
    );
    let record = principal
        .source_key
        .0
        .as_ref()
        .expect("the record is the source");
    let wire = serde_json::to_value(record).expect("the record serializes");
    assert_eq!(wire["api_key"], "litellm_proxy_master_key");
    assert_eq!(wire["user_id"], LITELLM_PROXY_ADMIN_NAME);
    assert_eq!(wire["user_role"], "proxy_admin");
    assert!(matches!(
        super::master_key_context(Some(&SecretString::from("other")), &master),
        Ok(None)
    ));
    assert!(matches!(
        super::master_key_context(Some(&SecretString::from(String::new())), &master),
        Ok(None)
    ));
}

#[test]
fn master_key_context_is_a_proxy_admin_caller() {
    let master = SecretString::from(MASTER_TEXT.to_owned());
    let Ok(Some(context)) = super::master_key_context(Some(&master), &master) else {
        panic!("the matching master key authenticates");
    };
    let admin = AdminCaller::from_principal(&context.principal);
    assert!(admin.proxy_admin);
    assert_eq!(admin.user_id, Some(LITELLM_PROXY_ADMIN_NAME));
}
