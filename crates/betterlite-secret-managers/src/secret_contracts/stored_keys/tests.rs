#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_pyhost::json_values::JsonValue;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use tokio::time::Instant;

use super::error::StoredKeyError;
use super::{StoredBackend, StoredKeyMap, StoredKeyWriter as _};
use crate::cyberark::CyberArkSecretManager;
use crate::cyberark::transport::{ConjurRequest, ConjurResponse, ConjurTransport, HttpMethod};
use crate::secret_contracts::RotationError;
use crate::secret_contracts::options::{DeleteOptions, SecretOptions, SecretRotation, SecretWrite};
use crate::vault::HashicorpSecretManager;
use crate::vault::transport::{VaultMethod, VaultRequest, VaultResponse, VaultTransport};

#[derive(Debug, Error)]
#[error("connection refused")]
struct Refused;

#[derive(Debug, Clone)]
struct SeenVault {
    method: VaultMethod,
    url: String,
    body: Option<String>,
}

struct RecordingVault {
    routes: BTreeMap<String, (u16, String)>,
    seen: Mutex<Vec<SeenVault>>,
}

impl RecordingVault {
    fn answer(&self, request: VaultRequest) -> VaultResponse {
        let route = vault_route(request.method, &request.url);
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SeenVault {
                method: request.method,
                url: request.url,
                body: request.body.map(|body| body.expose_secret().to_owned()),
            });
        self.lookup(&route)
    }

    fn lookup(&self, route: &str) -> VaultResponse {
        let (status, body) = self
            .routes
            .get(route)
            .cloned()
            .unwrap_or((404_u16, String::new()));
        VaultResponse {
            status,
            body: SecretString::from(body),
        }
    }

    fn seen(&self) -> Vec<SeenVault> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn vault_route(method: VaultMethod, url: &str) -> String {
    let verb = match method {
        VaultMethod::Get => "GET",
        VaultMethod::Post => "POST",
        VaultMethod::Delete => "DELETE",
    };
    format!("{verb} {url}")
}

impl VaultTransport for Arc<RecordingVault> {
    type Error = Refused;

    fn send(
        &self,
        request: VaultRequest,
    ) -> impl Future<Output = Result<VaultResponse, Refused>> + Send {
        ready(Ok(self.answer(request)))
    }

    fn send_blocking(&self, request: VaultRequest) -> Result<VaultResponse, Refused> {
        Ok(self.answer(request))
    }
}

fn vault_manager(
    script: &[(VaultMethod, &str, u16, &str)],
) -> (
    HashicorpSecretManager<Arc<RecordingVault>>,
    Arc<RecordingVault>,
) {
    let routes = script
        .iter()
        .map(|(method, url, status, body)| {
            (vault_route(*method, url), (*status, (*body).to_owned()))
        })
        .collect();
    let transport = Arc::new(RecordingVault {
        routes,
        seen: Mutex::new(Vec::new()),
    });
    let environment = BTreeMap::from([("HCP_VAULT_TOKEN".to_owned(), "token".to_owned())]);
    let manager =
        HashicorpSecretManager::new(&environment, Arc::clone(&transport), Arc::new(Instant::now))
            .unwrap();
    (manager, transport)
}

fn params(entries: &[(&str, JsonValue)]) -> StoredKeyMap {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn vault_params() -> StoredKeyMap {
    params(&[("namespace", JsonValue::String("team-ns".to_owned()))])
}

const OLD_URL: &str = "http://127.0.0.1:8200/v1/team-ns/secret/data/litellm/old";
const NEW_URL: &str = "http://127.0.0.1:8200/v1/team-ns/secret/data/litellm/new";

#[tokio::test]
async fn stored_cyberark_writer_preserves_current_not_found() {
    let routes = BTreeMap::from([
        (
            AUTH_ROUTE.to_owned(),
            (200_u16, "{\"protected\":\"abc\"}".to_owned()),
        ),
        (POLICY_ROUTE.to_owned(), (201_u16, String::new())),
    ]);
    let (manager, transport) = cyberark_manager(routes);
    let value = SecretString::from("sk-new");
    let result = manager
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old",
            new_secret_name: "litellm/new",
            new_secret_value: &value,
            options: SecretOptions::default(),
        })
        .await;
    let Err(error) = result else {
        panic!("a missing current key must remain a rotation error");
    };
    assert!(matches!(error, RotationError::CurrentSecretNotFound));
    assert!(transport.seen().iter().any(|entry| {
        entry.route == format!("GET {CONJUR_BASE}/secrets/default/variable/litellm%2Fold")
    }));
}

#[tokio::test]
async fn stored_cyberark_writer_preserves_new_secret_not_verified() {
    let routes = BTreeMap::from([
        (
            AUTH_ROUTE.to_owned(),
            (200_u16, "{\"protected\":\"abc\"}".to_owned()),
        ),
        (POLICY_ROUTE.to_owned(), (201_u16, String::new())),
        (
            format!("GET {CONJUR_BASE}/secrets/default/variable/litellm%2Fold"),
            (200_u16, "sk-old".to_owned()),
        ),
        (
            format!("POST {CONJUR_BASE}/secrets/default/variable/litellm%2Fnew"),
            (500_u16, String::new()),
        ),
    ]);
    let (manager, transport) = cyberark_manager(routes);
    let value = SecretString::from("sk-new");
    let result = manager
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old",
            new_secret_name: "litellm/new",
            new_secret_value: &value,
            options: SecretOptions::default(),
        })
        .await;
    let Err(error) = result else {
        panic!("an unverified new key must remain a rotation error");
    };
    assert!(matches!(error, RotationError::NewSecretNotVerified));
    assert!(transport.seen().iter().any(|entry| {
        entry.route == format!("GET {CONJUR_BASE}/secrets/default/variable/litellm%2Fnew")
    }));
}

#[tokio::test]
async fn stored_vault_writer_writes_with_team_namespace() {
    let alias_url = "http://127.0.0.1:8200/v1/team-ns/secret/data/litellm/alias";
    let created = r#"{"request_id":"req-1"}"#;
    let (manager, transport) = vault_manager(&[(VaultMethod::Post, alias_url, 200, created)]);
    let team = vault_params();
    let value = SecretString::from("sk-1");
    let written = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias",
            secret_value: &value,
            description: Some("desc"),
            options: SecretOptions {
                optional_params: Some(&team),
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap();
    assert_eq!(
        written.get("request_id").and_then(JsonValue::as_str),
        Some("req-1")
    );
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen.iter().all(|entry| entry.url.contains("/v1/team-ns/")));
    assert_eq!(seen[0].method, VaultMethod::Post);
    assert!(seen[0].body.as_deref().is_some_and(
        |body| body.contains("\"key\":\"sk-1\"") && body.contains("\"description\":\"desc\"")
    ));
}

#[tokio::test]
async fn stored_vault_writer_reads_with_team_namespace() {
    let alias_url = "http://127.0.0.1:8200/v1/team-ns/secret/data/litellm/alias";
    let read_body = r#"{"data":{"data":{"key":"sk-1"}}}"#;
    let (manager, transport) = vault_manager(&[(VaultMethod::Get, alias_url, 200, read_body)]);
    let team = vault_params();
    let read = manager
        .async_read_secret(
            "litellm/alias",
            SecretOptions {
                optional_params: Some(&team),
                timeout: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.expose_secret(), "sk-1");
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen.iter().all(|entry| entry.url.contains("/v1/team-ns/")));
    assert_eq!(seen[0].method, VaultMethod::Get);
}

#[tokio::test]
async fn stored_vault_writer_deletes_with_team_namespace() {
    let alias_url = "http://127.0.0.1:8200/v1/team-ns/secret/data/litellm/alias";
    let (manager, transport) = vault_manager(&[(VaultMethod::Delete, alias_url, 204, "")]);
    let team = vault_params();
    let deleted = manager
        .async_delete_secret(
            "litellm/alias",
            DeleteOptions {
                recovery_window_in_days: 7,
                operation: SecretOptions {
                    optional_params: Some(&team),
                    timeout: None,
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        deleted.get("status").and_then(JsonValue::as_str),
        Some("success")
    );
    assert!(
        deleted
            .get("message")
            .and_then(JsonValue::as_str)
            .is_some_and(|message| message.contains("litellm/alias"))
    );
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen.iter().all(|entry| entry.url.contains("/v1/team-ns/")));
    assert_eq!(seen[0].method, VaultMethod::Delete);
}

#[tokio::test]
async fn stored_vault_writer_rotates_to_new_name_with_team_namespace() {
    let read_old = r#"{"data":{"data":{"key":"sk-1"}}}"#;
    let read_new = r#"{"data":{"data":{"key":"sk-2"}}}"#;
    let rotated = r#"{"request_id":"req-2","data":{"version":2}}"#;
    let (manager, transport) = vault_manager(&[
        (VaultMethod::Get, OLD_URL, 200, read_old),
        (VaultMethod::Post, NEW_URL, 200, rotated),
        (VaultMethod::Get, NEW_URL, 200, read_new),
        (VaultMethod::Delete, OLD_URL, 204, ""),
    ]);
    let team = vault_params();
    let value = SecretString::from("sk-2");
    let outcome = manager
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old",
            new_secret_name: "litellm/new",
            new_secret_value: &value,
            options: SecretOptions {
                optional_params: Some(&team),
                timeout: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(
        outcome.get("request_id").and_then(JsonValue::as_str),
        Some("req-2")
    );
    let seen = transport.seen();
    assert_eq!(seen.len(), 4);
    assert!(seen.iter().all(|entry| entry.url.contains("/v1/team-ns/")));
    assert_eq!(seen[0].url, OLD_URL);
    assert_eq!(seen[1].url, NEW_URL);
    assert!(seen[1].body.as_deref().is_some_and(
        |body| body.contains("\"key\":\"sk-2\"") && body.contains("Rotated from litellm/old")
    ));
    assert_eq!(seen[2].method, VaultMethod::Get);
    assert_eq!(seen[3].url, OLD_URL);
}

#[tokio::test]
async fn stored_vault_writer_maps_error_status() {
    let url = "http://127.0.0.1:8200/v1/secret/data/litellm/bad";
    let (manager, transport) = vault_manager(&[(VaultMethod::Post, url, 500, "")]);
    let value = SecretString::from("sk-bad");
    let failed = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/bad",
            secret_value: &value,
            description: None,
            options: SecretOptions {
                optional_params: None,
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap();
    assert_eq!(
        failed.get("status").and_then(JsonValue::as_str),
        Some("error")
    );
    assert!(
        failed
            .get("message")
            .and_then(JsonValue::as_str)
            .is_some_and(|message| !message.is_empty())
    );
    assert_eq!(transport.seen().len(), 1);
}

#[tokio::test]
async fn stored_vault_writer_rejects_invalid_params() {
    let (manager, transport) = vault_manager(&[]);
    let invalid = params(&[("namespace", JsonValue::from(7_i64))]);
    let value = SecretString::from("sk-bad");
    let error = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/bad",
            secret_value: &value,
            description: None,
            options: SecretOptions {
                optional_params: Some(&invalid),
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, StoredKeyError::Params(_)));
    assert!(transport.seen().is_empty());
}

#[tokio::test]
async fn stored_vault_writer_maps_invalid_response_to_status() {
    let url = "http://127.0.0.1:8200/v1/secret/data/litellm/bad";
    let (manager, transport) = vault_manager(&[(VaultMethod::Post, url, 200, "[]")]);
    let value = SecretString::from("sk-bad");
    let response = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/bad",
            secret_value: &value,
            description: None,
            options: SecretOptions {
                optional_params: None,
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap();
    assert_eq!(
        response.get("status").and_then(JsonValue::as_str),
        Some("error")
    );
    assert!(
        response
            .get("message")
            .and_then(JsonValue::as_str)
            .is_some_and(|message| message.contains("not a JSON object"))
    );
    assert_eq!(transport.seen().len(), 1);
}

#[derive(Debug, Clone)]
struct SeenConjur {
    route: String,
    body: Option<String>,
}

struct RecordingConjur {
    routes: BTreeMap<String, (u16, String)>,
    seen: Mutex<Vec<SeenConjur>>,
}

impl RecordingConjur {
    fn answer(&self, request: ConjurRequest<'_>) -> ConjurResponse {
        let ConjurRequest {
            method,
            url,
            body: request_body,
            ..
        } = request;
        let route = match method {
            HttpMethod::Get => format!("GET {url}"),
            HttpMethod::Post => format!("POST {url}"),
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SeenConjur {
                route: route.clone(),
                body: request_body.map(|secret| secret.expose_secret().to_owned()),
            });
        let (status, response_body) = self
            .routes
            .get(&route)
            .cloned()
            .unwrap_or((404_u16, String::new()));
        ConjurResponse {
            status,
            body: SecretString::from(response_body),
        }
    }

    fn seen(&self) -> Vec<SeenConjur> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ConjurTransport for Arc<RecordingConjur> {
    type Error = Refused;

    fn send<'borrowed>(
        &'borrowed self,
        request: ConjurRequest<'borrowed>,
    ) -> impl Future<Output = Result<ConjurResponse, Refused>> + Send {
        ready(Ok(self.answer(request)))
    }

    fn send_blocking(&self, request: ConjurRequest<'_>) -> Result<ConjurResponse, Refused> {
        Ok(self.answer(request))
    }
}

const CONJUR_BASE: &str = "http://127.0.0.1:8080";
const AUTH_ROUTE: &str = "POST http://127.0.0.1:8080/authn/default/admin/authenticate";
const POLICY_ROUTE: &str = "POST http://127.0.0.1:8080/policies/default/policy/root";

fn conjur_routes() -> BTreeMap<String, (u16, String)> {
    BTreeMap::from([
        (
            AUTH_ROUTE.to_owned(),
            (200_u16, "{\"protected\":\"abc\"}".to_owned()),
        ),
        (POLICY_ROUTE.to_owned(), (201_u16, String::new())),
        (
            format!("POST {CONJUR_BASE}/secrets/default/variable/litellm%2Falias"),
            (201_u16, String::new()),
        ),
        (
            format!("GET {CONJUR_BASE}/secrets/default/variable/litellm%2Falias"),
            (200_u16, "sk-1".to_owned()),
        ),
        (
            format!("GET {CONJUR_BASE}/secrets/default/variable/litellm%2Fold"),
            (200_u16, "old-secret".to_owned()),
        ),
        (
            format!("POST {CONJUR_BASE}/secrets/default/variable/litellm%2Fnew"),
            (201_u16, String::new()),
        ),
    ])
}

fn cyberark_manager(
    routes: BTreeMap<String, (u16, String)>,
) -> (
    CyberArkSecretManager<Arc<RecordingConjur>>,
    Arc<RecordingConjur>,
) {
    let transport = Arc::new(RecordingConjur {
        routes,
        seen: Mutex::new(Vec::new()),
    });
    let environment = BTreeMap::from([("CYBERARK_API_KEY".to_owned(), "key".to_owned())]);
    let manager =
        CyberArkSecretManager::new(&environment, Arc::clone(&transport), Arc::new(Instant::now))
            .unwrap();
    (manager, transport)
}

#[tokio::test]
async fn stored_cyberark_writer_writes_and_reads() {
    let (manager, transport) = cyberark_manager(conjur_routes());
    let team = vault_params();
    let value = SecretString::from("sk-1");
    let written = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/alias",
            secret_value: &value,
            description: None,
            options: SecretOptions {
                optional_params: Some(&team),
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap();
    assert_eq!(
        written.get("status").and_then(JsonValue::as_str),
        Some("success")
    );
    let read = manager
        .async_read_secret("litellm/alias", SecretOptions::default())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.expose_secret(), "sk-1");
    let seen = transport.seen();
    assert!(seen.iter().any(|entry| entry.route
        == format!("POST {CONJUR_BASE}/secrets/default/variable/litellm%2Falias")
        && entry.body.as_deref() == Some("sk-1")));
    assert!(
        seen.iter()
            .any(|entry| entry.body.as_deref() == Some("- !variable \"litellm/alias\"\n"))
    );
}

#[tokio::test]
async fn stored_cyberark_writer_rotates_to_new_name() {
    let (manager, transport) = cyberark_manager(conjur_routes());
    let team = vault_params();
    let value = SecretString::from("new-secret");
    let rotated = manager
        .async_rotate_secret(SecretRotation {
            current_secret_name: "litellm/old",
            new_secret_name: "litellm/new",
            new_secret_value: &value,
            options: SecretOptions {
                optional_params: Some(&team),
                timeout: None,
            },
        })
        .await
        .unwrap();
    assert_eq!(
        rotated.get("status").and_then(JsonValue::as_str),
        Some("success")
    );
    assert!(
        rotated
            .get("message")
            .and_then(JsonValue::as_str)
            .is_some_and(|message| message.contains("litellm/new"))
    );
    let seen = transport.seen();
    assert!(
        seen.iter().any(|entry| entry.route
            == format!("GET {CONJUR_BASE}/secrets/default/variable/litellm%2Fold"))
    );
    assert!(seen.iter().any(|entry| entry.route
        == format!("POST {CONJUR_BASE}/secrets/default/variable/litellm%2Fnew")
        && entry.body.as_deref() == Some("new-secret")));
    assert!(
        seen.iter()
            .any(|entry| entry.body.as_deref() == Some("- !variable \"litellm/new\"\n"))
    );
}

#[tokio::test]
async fn stored_cyberark_writer_reads_with_a_fresh_manager() {
    let (fresh, transport) = cyberark_manager(conjur_routes());
    let team = vault_params();
    let fetched = fresh
        .async_read_secret(
            "litellm/alias",
            SecretOptions {
                optional_params: Some(&team),
                timeout: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.expose_secret(), "sk-1");
    let seen = transport.seen();
    assert!(seen.iter().any(|entry| entry.route
        == format!("GET {CONJUR_BASE}/secrets/default/variable/litellm%2Falias")));
}

#[test]
fn stored_cyberark_backend_ignores_team_params() {
    let team = vault_params();
    let params =
        <CyberArkSecretManager<Arc<RecordingConjur>> as StoredBackend>::stored_params(Some(&team))
            .unwrap();
    assert_eq!(params, None);
}

#[tokio::test]
async fn stored_cyberark_writer_deletes_as_not_supported() {
    let (manager, transport) = cyberark_manager(BTreeMap::new());
    let team = vault_params();
    let deleted = manager
        .async_delete_secret(
            "litellm/alias",
            DeleteOptions {
                recovery_window_in_days: 7,
                operation: SecretOptions {
                    optional_params: Some(&team),
                    timeout: None,
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(
        deleted.get("status").and_then(JsonValue::as_str),
        Some("not_supported")
    );
    assert!(transport.seen().is_empty());
}

#[tokio::test]
async fn stored_cyberark_writer_rejects_unsafe_name() {
    let (manager, transport) = cyberark_manager(BTreeMap::new());
    let value = SecretString::from("sk-1");
    let outcome = manager
        .async_write_secret(SecretWrite {
            secret_name: "litellm/bad\u{1}",
            secret_value: &value,
            description: None,
            options: SecretOptions {
                optional_params: None,
                timeout: None,
            },
            tags: None,
        })
        .await
        .unwrap();
    assert_eq!(
        outcome.get("status").and_then(JsonValue::as_str),
        Some("error")
    );
    assert!(transport.seen().is_empty());
}
