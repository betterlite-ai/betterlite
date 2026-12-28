#![cfg(test)]

use axum::Router;
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_azure::azure_client_secret::transport::{Clock, HttpReply, HttpRequest, Transport};
use betterlite_azure::azure_username_password::transport as password;
use betterlite_azure::oidc_exchange::transport as oidc;
use rstest::rstest;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use tokio::sync::OnceCell;
use tower::ServiceExt as _;

use super::super::dispatch::azure::Grants;
use super::{
    DeleteState, OK, answer_of, caller_through_key_stage, delete, deployment, gateway,
    pre_call_step, routes, seen_lines, upstream,
};

#[derive(Default)]
struct Authority {
    offline: AtomicBool,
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
    fn respond(&self, url: &str, form: &[(String, String)], tenant: &str) -> io::Result<HttpReply> {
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
            let identity = if tenant == "organizations" {
                assert_eq!(fields.get("grant_type").unwrap(), "password");
                assert_eq!(fields.get("username").unwrap(), "user@example.com");
                assert!(fields.get("password").unwrap().starts_with("password-"));
                // The shared provider's transport contract supplies MSAL account claims.
                r#","id_token_claims":{"aud":"client","iss":"https://login.microsoftonline.com/tenant/v2.0","sub":"subject","preferred_username":"user@example.com"}"#
            } else {
                assert_eq!(fields.get("grant_type").unwrap(), "client_credentials");
                assert!(fields.get("client_secret").unwrap().starts_with("client-"));
                ""
            };
            let sequence = self.grants.fetch_add(1, Ordering::Relaxed);
            if self.offline.load(Ordering::Relaxed) {
                return Err(io::Error::from(io::ErrorKind::ConnectionRefused));
            }
            format!(r#"{{"access_token":"issued-{sequence}","expires_in":3600{identity}}}"#)
        };
        Ok(HttpReply {
            status: 200,
            body: SecretString::from(body),
        })
    }
}

impl Transport for Authority {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        self.respond(&request.url, &request.form, "tenant")
    }
}

impl password::Transport for Authority {
    fn send(&self, request: &password::HttpRequest) -> io::Result<HttpReply> {
        self.respond(&request.url, &request.form, "organizations")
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

fn app_for(base: &str, credential: &str) -> (Router, Arc<Authority>) {
    let (server, _) = gateway(&models_for(base, credential));
    let authority = Arc::new(Authority::default());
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
#[case::password(USER)]
#[case::client_secret(CLIENT)]
#[tokio::test]
async fn unavailable_authority_stops_delete(#[case] credentials: &str) {
    let (base, deletes, _files) = upstream(StatusCode::OK, OK).await;
    let (app, authority) = app_for(&base, credentials);
    authority.offline.store(true, Ordering::Relaxed);
    let (code, body) = answer_of(send(&app, "initial").await).await;
    assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body.pointer("/error/code").unwrap(), "500");
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "internal_server_error"
    );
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
    let (app, authority) = app_for(&base, credentials);
    let (code, body) = answer_of(send(&app, "initial").await).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    authority.offline.store(true, Ordering::Relaxed);
    assert_eq!(send(&app, "initial").await.status(), StatusCode::OK);
    authority.offline.store(false, Ordering::Relaxed);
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
    let (app, authority) = app_for(&base, USER);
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
