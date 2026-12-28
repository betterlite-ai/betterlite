#![cfg(test)]

use crate::redis_cloud_auth::azure_http::AzureHttp;
use axum::Router;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_azure::azure_client_secret::transport::{
    Clock, HttpMethod, HttpReply, HttpRequest, Transport,
};
use betterlite_azure::azure_username_password::token::decode_password_token;
use betterlite_azure::azure_username_password::transport as password;
use betterlite_azure::oidc_exchange::transport as oidc;
use betterlite_http_fixture::{reply::reply, server::serve};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use std::{fs, io, path::PathBuf};
use tokio::runtime::Handle;
use tokio::sync::OnceCell;
use tower::ServiceExt as _;

use super::super::dispatch::azure::{
    Grants,
    password::{Password, password_grant, rejected},
};
use super::{
    DeleteState, OK, answer_of, caller_through_key_stage, delete, deployment, gateway,
    pre_call_step, routes, seen_lines, upstream,
};

const VALID: &str = include_str!("../../../../fuzz/corpus/azure_password_grant/valid");
const WRONG_AUDIENCE: &str =
    include_str!("../../../../fuzz/corpus/azure_password_grant/wrong-audience");
const MISSING_EXP: &str = include_str!("../../../../fuzz/corpus/azure_password_grant/missing-exp");
const JSON: &str = "application/json";
const ERROR: &str = r#"{"error":"invalid_grant"}"#;
const STRUCTURED: &str = r#"{"error":{"code":"unauthorized","message":"denied"}}"#;
const DENIED: &str = r#"{"error":"invalid_grant","error_description":"denied"}"#;

struct Authority {
    http: Arc<AzureHttp>,
    grant: &'static str,
    media: &'static str,
    status: u16,
    grants: AtomicU32,
    time: AtomicU32,
}

impl oidc::Clock for Authority {
    fn now_unix_seconds(&self) -> f64 {
        f64::from(self.time.load(Ordering::Relaxed))
    }
}

impl Clock for Authority {
    fn now_unix_seconds(&self) -> i64 {
        i64::from(self.time.load(Ordering::Relaxed))
    }
}

impl Authority {
    fn respond(&self, url: &str, form: &[(String, String)], tenant: &str) -> HttpReply {
        let body = if url.ends_with("/openid-configuration") {
            let root = format!("https://login.microsoftonline.com/{tenant}");
            format!(
                r#"{{"issuer":"{root}/v2.0","authorization_endpoint":"{root}/oauth2/v2.0/authorize","token_endpoint":"{root}/oauth2/v2.0/token"}}"#
            )
        } else if url.contains("/common/userrealm/") {
            "{}".to_owned()
        } else {
            assert!(url.ends_with("/oauth2/v2.0/token"), "{url}");
            let fields = form.iter().cloned().collect::<BTreeMap<_, _>>();
            assert_eq!(fields.get("client_id").unwrap(), "client");
            if tenant == "organizations" {
                assert_eq!(fields.get("grant_type").unwrap(), "password");
                assert_eq!(fields.get("username").unwrap(), "user@example.com");
                assert!(fields.get("password").unwrap().starts_with("password-"));
            } else {
                assert_eq!(fields.get("grant_type").unwrap(), "client_credentials");
                assert!(fields.get("client_secret").unwrap().starts_with("client-"));
            }
            let sequence = self.grants.fetch_add(1, Ordering::Relaxed);
            if self.status != 200 {
                return HttpReply {
                    status: self.status,
                    body: SecretString::from(self.grant),
                };
            }
            self.grant.replace("issued", &format!("issued-{sequence}"))
        };
        HttpReply {
            status: 200,
            body: SecretString::from(body),
        }
    }
}

impl Transport for Authority {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        Ok(self.respond(&request.url, &request.form, "tenant"))
    }
}
impl password::Transport for Password<Authority> {
    fn send(&self, request: &password::HttpRequest) -> io::Result<HttpReply> {
        let response = self.0.respond(&request.url, &request.form, "organizations");
        if request.method == HttpMethod::Get {
            return Ok(response);
        }
        let status = format!("{} Authority", response.status);
        let header = [("content-type", self.0.media)];
        let headers: &[(&str, &str)] = if self.0.media.is_empty() {
            &[]
        } else {
            &header
        };
        let answer = reply(&status, headers, response.body.expose_secret());
        let listener = serve(answer, Duration::ZERO).unwrap();
        let mut local = request.clone();
        local.url = format!("http://{}/token", listener.address);
        let adapter = Password(Arc::clone(&self.0.http));
        let result = password::Transport::send(&adapter, &local);
        let posted = listener.finish().unwrap();
        assert!(posted.line.starts_with("POST /token "));
        assert!(posted.body.contains("grant_type=password"));
        result
    }
}
impl oidc::Transport for Authority {
    fn post_form(
        &self,
        _url: &str,
        _form: &[(String, SecretString)],
    ) -> io::Result<oidc::HttpReply> {
        panic!("no OIDC assertion configured")
    }
}

const USER: &str = "azure_username: user@example.com\n      azure_password: password-secret";
const CLIENT: &str = "tenant_id: tenant\n      client_secret: client-secret";

fn models_for(base: &str, credential: &str) -> String {
    let configured = |name: &str, fields: &str| {
        deployment(name, name, base.trim_end_matches("/v1"))
            .replace(
                "openai/gpt-4o",
                "azure/gpt-4o\n      api_version: '2024-02-01'",
            )
            .replace(
                "api_key: sk-batch-read",
                &format!("client_id: client\n      {fields}"),
            )
    };
    let mut models = configured("initial", credential);
    let rotated = credential.replace("-secret", "-changed");
    models.push_str(configured("rotated", &rotated).trim_start_matches("model_list:\n"));
    let version = configured("version", credential).replace("2024-02-01", "2024-06-01");
    models.push_str(version.trim_start_matches("model_list:\n"));
    models
}

fn app_for(
    base: &str,
    credential: &str,
    status: u16,
    grant: &'static str,
    media: &'static str,
) -> (Router, Arc<Authority>) {
    let (server, _) = gateway(&models_for(base, credential));
    let http = Arc::new(AzureHttp {
        runtime: Handle::current(),
        client: server.shared.client.clone(),
    });
    let authority = Arc::new(Authority {
        http,
        status,
        grant,
        media,
        grants: AtomicU32::new(0),
        time: AtomicU32::new(0),
    });
    let clock = Arc::<Authority>::clone(&authority);
    let grants = Grants::new(&server, Arc::clone(&authority), clock).unwrap();
    let app = routes(DeleteState {
        azure: OnceCell::from(grants),
        step: pre_call_step(&server),
        server,
    });
    (app, authority)
}

async fn send(app: &Router, model: &str) -> Response {
    let mut request = delete(&format!("/files/f?model={model}"));
    request.extensions_mut().insert(caller_through_key_stage(
        r#"{"user_role":"proxy_admin","api_key":"sk-test"}"#,
    ));
    app.clone().oneshot(request).await.unwrap()
}

#[rstest]
#[case::bad_request(400, JSON, DENIED, 400, "invalid_request_error")]
#[case::forbidden(403, JSON, DENIED, 403, "permission_error")]
#[case::error_only(403, JSON, ERROR, 403, "permission_error")]
#[case::plain_text(403, "text/plain", ERROR, 500, "internal_server_error")]
#[case::structured(403, JSON, STRUCTURED, 403, "permission_error")]
#[case::missing_type(403, "", STRUCTURED, 403, "permission_error")]
#[case::text_json(403, "text/json", ERROR, 403, "permission_error")]
#[case::xml_fallback(403, "application/xml", ERROR, 403, "permission_error")]
#[case::mixed(
    403,
    JSON,
    r#"{"access_token":"issued","error":"invalid_grant"}"#,
    500,
    "internal_server_error"
)]
#[case::json_suffix(
    403,
    "Application/Problem+Json; charset=utf-8",
    ERROR,
    403,
    "permission_error"
)]
#[case::empty_forbidden(403, JSON, "{}", 500, "internal_server_error")]
#[case::description_only(
    403,
    JSON,
    r#"{"error_description":"denied"}"#,
    500,
    "internal_server_error"
)]
#[case::invalid_body(403, JSON, "invalid response", 500, "internal_server_error")]
#[case::not_a_rejection(403, JSON, VALID, 500, "internal_server_error")]
#[case::positional(
    403,
    JSON,
    r#"[null,"invalid_grant",null]"#,
    500,
    "internal_server_error"
)]
#[case::unavailable(503, JSON, DENIED, 500, "internal_server_error")]
#[case::wrong_audience(200, JSON, WRONG_AUDIENCE, 500, "internal_server_error")]
#[case::missing_expiry(200, JSON, MISSING_EXP, 500, "internal_server_error")]
#[tokio::test]
async fn password_rejection(
    #[case] upstream_status: u16,
    #[case] media: &'static str,
    #[case] grant: &'static str,
    #[case] status: u16,
    #[case] kind: &str,
) {
    let (base, deletes, _files) = upstream(StatusCode::OK, OK).await;
    let (app, authority) = app_for(&base, USER, upstream_status, grant, media);
    let (code, body) = answer_of(send(&app, "initial").await).await;
    assert_eq!(code.as_u16(), status, "{body}");
    assert_eq!(body.pointer("/error/code").unwrap(), &status.to_string());
    assert_eq!(body.pointer("/error/type").unwrap(), kind);
    assert!(body.pointer("/error/param").unwrap().is_null());
    assert!(seen_lines(&deletes).is_empty());
    assert_eq!(authority.grants.load(Ordering::Relaxed), 1);
}

#[rstest]
#[case::password(USER)]
#[case::client_secret(CLIENT)]
#[tokio::test]
async fn azure_provider_reuse(#[case] credentials: &str) {
    let (base, deletes, _files) = upstream(StatusCode::OK, OK).await;
    let (app, authority) = app_for(&base, credentials, 200, VALID, JSON);
    let (code, body) = answer_of(send(&app, "initial").await).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(send(&app, "initial").await.status(), StatusCode::OK);
    assert_eq!(authority.grants.load(Ordering::Relaxed), 1);
    assert_eq!(send(&app, "rotated").await.status(), StatusCode::OK);
    assert_eq!(send(&app, "initial").await.status(), StatusCode::OK);
    assert_eq!(authority.grants.load(Ordering::Relaxed), 2);
    authority.time.store(3601, Ordering::Relaxed);
    assert_eq!(send(&app, "initial").await.status(), StatusCode::OK);
    assert_eq!(authority.grants.load(Ordering::Relaxed), 3);
    assert_eq!(
        seen_lines(&deletes),
        [
            "DELETE /openai/files/f Bearer issued-0",
            "DELETE /openai/files/f Bearer issued-0",
            "DELETE /openai/files/f Bearer issued-1",
            "DELETE /openai/files/f Bearer issued-0",
            "DELETE /openai/files/f Bearer issued-2",
        ]
    );
}

#[tokio::test]
async fn password_client_versions() {
    let (base, deletes, _files) = upstream(StatusCode::OK, OK).await;
    let (app, authority) = app_for(&base, USER, 200, VALID, JSON);
    assert_eq!(send(&app, "initial").await.status(), StatusCode::OK);
    assert_eq!(send(&app, "version").await.status(), StatusCode::OK);
    assert_eq!(authority.grants.load(Ordering::Relaxed), 2);
    assert_eq!(
        seen_lines(&deletes),
        [
            "DELETE /openai/files/f Bearer issued-0",
            "DELETE /openai/files/f Bearer issued-1",
        ]
    );
}

#[rstest]
fn replays_the_azure_password_grant_corpus(
    #[files("fuzz/corpus/azure_password_grant/*")] path: PathBuf,
) {
    let bytes = fs::read(&path).unwrap();
    let result = password_grant(&bytes, "client");
    let rejection = rejected("", &bytes);
    match path.file_name().unwrap().to_str() {
        Some("valid" | "audiences") => {
            assert!(!rejection.unwrap());
            let body = result.unwrap();
            let text = body.expose_secret();
            assert!(!text.contains("unused-refresh"));
            assert!(!text.contains(r#""id_token""#));
            let decoded = decode_password_token(text.as_bytes()).unwrap();
            assert_eq!(decoded.record.client_id, "client");
            assert_eq!(decoded.refresh_in, Some(1800));
            assert_eq!(decoded.expires_in, 3600);
        }
        Some("structured" | "oauth") => assert!(rejection.unwrap()),
        Some("mixed" | "empty") => assert!(!rejection.unwrap()),
        Some("invalid-json") => {
            let failure = rejection.unwrap_err();
            let cause = failure.get_ref().unwrap().source().unwrap();
            assert!(cause.is::<serde_json::Error>());
        }
        Some("wrong-audience" | "missing-exp" | "malformed") => {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }
        Some(_) | None => {}
    }
}

#[rstest]
#[case::response(r#""private-value""#, "invalid Azure password grant response")]
#[case::lifetime(
    r#"{"access_token":"private-value","id_token":"invalid","expires_in":"private-value"}"#,
    "invalid Azure password grant response"
)]
#[case::claims(MISSING_EXP, "invalid Azure identity claims")]
fn grant_decode_errors(#[case] body: &str, #[case] message: &str) {
    let error = password_grant(body.as_bytes(), "client").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(error.to_string(), message);
    let diagnostic = format!("{error:?}");
    assert!(diagnostic.contains(message));
    assert!(!diagnostic.contains("private-value"));
    let cause = error.get_ref().unwrap().source().unwrap();
    assert!(cause.is::<serde_json::Error>());
}

#[test]
fn password_requires_configured_client() {
    let mismatch = password_grant(VALID.as_bytes(), "Client").unwrap_err();
    assert_eq!(mismatch.kind(), io::ErrorKind::InvalidData);
    let converted = password_grant(WRONG_AUDIENCE.as_bytes(), "other").unwrap();
    let grant = decode_password_token(converted.expose_secret().as_bytes()).unwrap();
    assert_eq!(grant.record.client_id, "other");
}
