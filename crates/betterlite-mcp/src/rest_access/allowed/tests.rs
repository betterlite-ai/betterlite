#![cfg(test)]
use super::{AccessContexts, resolve_allowed_servers_with_ip_filter, resolve_server_id_for_rest};
use crate::registry::servers::ServerRegistry;
use crate::rest_access::error::{RestAccessError, RestDetail};
use crate::rest_access::tests::{auth as fixture_auth, registry, server};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use rstest::rstest;
use std::collections::BTreeSet;
use std::future::{Future, Ready, ready};
use std::sync::Mutex;

struct Fake {
    calls: Mutex<Vec<String>>,
    fault: Option<&'static str>,
    ids: Vec<String>,
}
impl Fake {
    fn new(ids: &[&str]) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fault: None,
            ids: ids.iter().copied().map(str::to_owned).collect(),
        }
    }

    fn respond<T, Reply>(
        &self,
        action: &str,
        auth: &UserAPIKeyAuth,
        reply: Reply,
    ) -> Ready<Result<T, RestAccessError>>
    where
        Reply: FnOnce(&str) -> T,
    {
        let encoded = serde_json::to_string(auth).unwrap();
        self.calls
            .lock()
            .unwrap()
            .push(format!("{action}:{encoded}"));
        ready(if self.fault == Some(action) {
            Err(RestAccessError::Port(format!("test-{action}")))
        } else {
            Ok(reply(&encoded))
        })
    }

    fn effective_contexts(encoded: &str) -> Vec<UserAPIKeyAuth> {
        assert_eq!(
            encoded,
            serde_json::to_string(&fixture_auth("test-caller")).unwrap()
        );
        vec![fixture_auth("test-first"), fixture_auth("test-second")]
    }

    fn server_ids(&self, encoded: &str) -> Vec<String> {
        if encoded == serde_json::to_string(&fixture_auth("test-first")).unwrap() {
            vec!["test-extra".to_owned(), "test-unknown".to_owned()]
        } else {
            self.ids.clone()
        }
    }
}
impl AccessContexts for Fake {
    fn contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, RestAccessError>> + Send {
        self.respond("contexts", auth, Self::effective_contexts)
    }
    fn allowed_servers(
        &self,
        context: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, RestAccessError>> + Send {
        self.respond("allowed", context, |encoded| self.server_ids(encoded))
    }
}

#[rstest]
#[case::id("test-id", true, None, "test-id")]
#[case::alias("test-alias", true, None, "test-id")]
#[case::name("test-server", true, None, "test-id")]
#[case::denied("test-alias", false, None, "test-alias")]
#[case::unknown("test-missing", true, None, "test-missing")]
#[case::blocked("test-alias", true, Some("203.0.113.1"), "test-alias")]
fn resolves_only_allowed_names(
    #[case] requested: &str,
    #[case] permitted: bool,
    #[case] ip: Option<&str>,
    #[case] expected: &str,
) {
    let mut record = server();
    record.fields.available_on_public_internet = false;
    let records = registry(vec![record]);
    let allowed = if permitted {
        BTreeSet::from(["test-id".to_owned()])
    } else {
        BTreeSet::new()
    };
    assert_eq!(
        resolve_server_id_for_rest(&records, requested, &allowed, ip),
        expected
    );
}

#[rstest]
#[case::no_ip(None, vec!["test-extra", "test-id", "test-private"])]
#[case::external(Some("203.0.113.1"), vec!["test-extra", "test-id"])]
#[case::internal(Some("127.0.0.1"), vec!["test-extra", "test-id", "test-private"])]
#[tokio::test]
async fn unions_contexts_in_registry_order(#[case] ip: Option<&str>, #[case] expected: Vec<&str>) {
    let records = union_registry();
    let port = Fake::new(&["test-id", "test-id", "test-private"]);
    let result = resolve_allowed_servers_with_ip_filter(
        &records,
        &port,
        &fixture_auth("test-caller"),
        "test-id",
        ip,
    )
    .await
    .unwrap();
    assert_eq!(result.canonical_server_id, "test-id");
    assert_eq!(
        result
            .servers
            .iter()
            .map(|record| record.fields.server_id.as_str())
            .collect::<Vec<_>>(),
        expected
    );
    assert_eq!(
        *port.calls.lock().unwrap(),
        vec![
            format!(
                "contexts:{}",
                serde_json::to_string(&fixture_auth("test-caller")).unwrap()
            ),
            format!(
                "allowed:{}",
                serde_json::to_string(&fixture_auth("test-first")).unwrap()
            ),
            format!(
                "allowed:{}",
                serde_json::to_string(&fixture_auth("test-second")).unwrap()
            )
        ]
    );
}

#[rstest]
#[case::alias("test-alias")]
#[case::name("test-server")]
#[tokio::test]
async fn canonicalizes_success(#[case] requested: &str) {
    let records = registry(vec![server()]);
    let port = Fake::new(&["test-id"]);
    let result = resolve_allowed_servers_with_ip_filter(
        &records,
        &port,
        &fixture_auth("test-caller"),
        requested,
        None,
    )
    .await
    .unwrap();
    assert_eq!(result.canonical_server_id, "test-id");
    assert_eq!(result.servers.len(), 1);
}

#[rstest]
#[case::id("test-id", Some("203.0.113.1"), 403, "ip_filtering")]
#[case::alias("test-alias", Some("203.0.113.1"), 403, "ip_filtering")]
#[case::unknown("test-gone", Some("203.0.113.1"), 404, "server_not_found")]
#[case::no_ip("test-alias", None, 403, "access_denied")]
#[case::internal("test-id", Some("127.0.0.1"), 403, "access_denied")]
#[tokio::test]
async fn exact_refusals(
    #[case] requested: &str,
    #[case] ip: Option<&str>,
    #[case] status: u16,
    #[case] code: &str,
) {
    let mut record = server();
    record.fields.available_on_public_internet = false;
    let records = registry(vec![record]);
    let port = Fake::new(&[]);
    let message = match code {
        "ip_filtering" => format!(
            "MCP server '{requested}' is not accessible from your IP address (203.0.113.1). This server is restricted to internal networks only. To make it externally accessible, set 'available_on_public_internet: true' in the server configuration."
        ),
        "server_not_found" => format!("MCP server '{requested}' was not found"),
        _ => format!("The key is not allowed to access server {requested}"),
    };
    assert_eq!(
        resolve_allowed_servers_with_ip_filter(
            &records,
            &port,
            &fixture_auth("test-caller"),
            requested,
            ip
        )
        .await
        .unwrap_err(),
        RestAccessError::Http {
            status,
            detail: RestDetail::ErrorMessage {
                error: code.to_owned(),
                message
            }
        }
    );
}

#[rstest]
#[case::contexts("contexts")]
#[case::allowed("allowed")]
#[tokio::test]
async fn propagates_port_errors(#[case] fault: &'static str) {
    let records = registry(vec![server()]);
    let port = Fake {
        fault: Some(fault),
        ..Fake::new(&[])
    };
    assert_eq!(
        resolve_allowed_servers_with_ip_filter(
            &records,
            &port,
            &fixture_auth("test-caller"),
            "test-id",
            None
        )
        .await
        .unwrap_err(),
        RestAccessError::Port(format!("test-{fault}"))
    );
}

fn union_registry() -> ServerRegistry {
    let mut extra = server();
    extra.fields.server_id = "test-extra".to_owned();
    let mut private = server();
    private.fields.server_id = "test-private".to_owned();
    private.fields.available_on_public_internet = false;
    registry(vec![extra, server(), private])
}
