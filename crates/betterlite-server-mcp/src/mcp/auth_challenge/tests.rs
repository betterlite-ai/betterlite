#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Mutex;
use std::time::Duration;

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::fixtures::admitted_subject;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::server_record::MCPServer;
use http::{HeaderMap, HeaderValue};
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::Barrier;

use super::{ChallengePorts, RequestScope, RequestView};
use super::{preemptive::PreemptiveInput, probe::ProbeAnswer};
use crate::mcp::transport_checks::McpHttpError;

pub(super) struct FakePorts {
    pub servers: Vec<MCPServer>,
    pub allowed: Vec<MCPServer>,
    pub discovered: Option<MCPServer>,
    pub fail: Option<&'static str>,
    pub stored_token: bool,
    pub answers: BTreeMap<String, ProbeAnswer>,
    pub probe_auth: Option<SecretString>,
    pub barrier: Option<Barrier>,
    pub calls: Mutex<Vec<String>>,
    pub warmed: Mutex<Vec<String>>,
}

impl FakePorts {
    pub(super) fn for_servers(servers: Vec<MCPServer>) -> Self {
        Self {
            servers,
            allowed: Vec::new(),
            discovered: None,
            fail: None,
            stored_token: false,
            answers: BTreeMap::new(),
            probe_auth: None,
            barrier: None,
            calls: Mutex::new(Vec::new()),
            warmed: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, step: &str, name: &str) -> Result<(), McpHttpError> {
        self.calls
            .lock()
            .map_err(|_poisoned| port_error())?
            .push(format!("{step}:{name}"));
        if self.fail == Some(step) {
            return Err(port_error());
        }
        Ok(())
    }

    fn discover(&self, server: MCPServer) -> Result<MCPServer, McpHttpError> {
        self.record("discover", &server.fields.server_id)?;
        Ok(self.discovered.clone().unwrap_or(server))
    }

    fn list_allowed(&self, scope: &RequestScope<'_>) -> Result<Vec<MCPServer>, McpHttpError> {
        self.record("allowed", &scope.mcp_servers.unwrap_or_default().join(","))?;
        Ok(self.allowed.clone())
    }

    fn merged_instructions(&self) -> Result<Option<String>, McpHttpError> {
        self.record("merge", "test-instructions")?;
        let mut warmed = self
            .warmed
            .lock()
            .map_err(|_poisoned| port_error())?
            .clone();
        warmed.sort();
        if warmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(warmed.join("\n")))
        }
    }
}

impl ChallengePorts for FakePorts {
    fn server_by_name(
        &self,
        name: &str,
        client_ip: Option<&str>,
    ) -> impl Future<Output = Result<Option<MCPServer>, McpHttpError>> + Send {
        assert_eq!(client_ip, Some("test-ip"));
        ready(self.record("lookup", name).map(|()| {
            self.servers
                .iter()
                .find(|server| server.fields.name == name)
                .cloned()
        }))
    }

    fn ensure_discovered(
        &self,
        server: MCPServer,
    ) -> impl Future<Output = Result<MCPServer, McpHttpError>> + Send {
        ready(self.discover(server))
    }

    fn has_user_oauth_token(
        &self,
        server: &MCPServer,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, McpHttpError>> + Send {
        if let Some(key) = auth {
            assert_eq!(key_identity(key).user_id, Some("test-user"));
        }
        ready(
            self.record("token", &server.fields.server_id)
                .map(|()| self.stored_token),
        )
    }

    fn preflight_token_exchange(
        &self,
        server: &MCPServer,
        input: &PreemptiveInput<'_>,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send {
        assert_eq!(input.view.effective_root_path, "/request-root");
        if let Some(headers) = input.oauth2_headers {
            assert_eq!(
                headers["Authorization"].expose_secret(),
                "Bearer test-token"
            );
        }
        if let Some(key) = input.scope.auth {
            assert_eq!(key_identity(key).user_id, Some("test-user"));
        }
        if let Some(raw) = input.raw_headers {
            assert_eq!(raw["x-test-raw"], "test-raw");
        }
        ready(self.record("preflight", &server.fields.server_id))
    }

    fn token_exchange_challenge(
        &self,
        server: &MCPServer,
        root_path: &str,
    ) -> impl Future<Output = McpHttpError> + Send {
        assert_eq!(root_path, "/request-root");
        self.record("exchange", &server.fields.server_id).unwrap();
        ready(port_error())
    }

    fn allowed_servers(
        &self,
        scope: &RequestScope<'_>,
    ) -> impl Future<Output = Result<Vec<MCPServer>, McpHttpError>> + Send {
        assert_eq!(scope.client_ip, Some("test-ip"));
        ready(self.list_allowed(scope))
    }

    fn refuse_empty_initialize(
        &self,
        allowed: &[MCPServer],
        scope: &RequestScope<'_>,
    ) -> impl Future<Output = Result<(), McpHttpError>> + Send {
        assert_eq!(scope.client_ip, Some("test-ip"));
        assert_eq!(allowed, self.allowed);
        ready(self.record("refuse", "test-grant"))
    }

    async fn cache_instructions(&self, server: &MCPServer) -> Result<(), McpHttpError> {
        self.record("cache", &server.fields.server_id)?;
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        self.warmed
            .lock()
            .map_err(|_poisoned| port_error())?
            .push(server.fields.server_id.clone());
        if server.fields.name == "test-fails" {
            return Err(port_error());
        }
        Ok(())
    }

    fn merge_instructions(
        &self,
        allowed: &[MCPServer],
    ) -> impl Future<Output = Result<Option<String>, McpHttpError>> + Send {
        assert_eq!(allowed, self.allowed);
        ready(self.merged_instructions())
    }

    async fn probe(
        &self,
        url: &str,
        authorization: &SecretString,
        timeout: Duration,
    ) -> ProbeAnswer {
        assert_eq!(timeout, Duration::from_secs(5));
        assert_eq!(
            authorization.expose_secret(),
            self.probe_auth
                .as_ref()
                .map(ExposeSecret::expose_secret)
                .unwrap_or_default()
        );
        self.record("probe", url).unwrap();
        if let Some(barrier) = &self.barrier {
            barrier.wait().await;
        }
        self.answers.get(url).cloned().unwrap()
    }
}

pub(super) fn server(name: &str, mode: &str) -> MCPServer {
    serde_json::from_str(&format!(
        r#"{{"server_id":"{name}-id","name":"{name}","alias":"{name}","transport":"http","auth_type":"{mode}","url":"https://{name}.test/mcp"}}"#
    )).unwrap()
}

pub(super) fn auth(admitted: bool) -> UserAPIKeyAuth {
    let fields = serde_json::from_str(r#"{"user_id":"test-user"}"#).unwrap();
    if admitted {
        admitted_subject(fields, None, false).unwrap()
    } else {
        UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
    }
}

pub(super) fn scope(names: &[String]) -> RequestScope<'_> {
    RequestScope {
        auth: None,
        mcp_servers: Some(names),
        client_ip: Some("test-ip"),
    }
}

pub(super) fn view(headers: &HeaderMap) -> RequestView<'_> {
    RequestView {
        base_url: "https://test-gateway.test",
        route_path: "/mcp/test-one",
        root_path: "/test-root",
        effective_root_path: "/request-root",
        headers,
    }
}

pub(super) fn port_error() -> McpHttpError {
    McpHttpError {
        status: 409,
        detail: JsonValue::String("test-port-error".to_owned()),
        headers: vec![("x-test".to_owned(), "test-error".to_owned())],
    }
}

pub(super) fn assert_calls(ports: &FakePorts, expected: &[&str]) {
    assert_eq!(*ports.calls.lock().unwrap(), expected);
}

pub(super) fn assert_challenge(error: &McpHttpError, expected: &str) {
    assert_eq!(error.status, 401);
    assert_eq!(error.detail, JsonValue::String("Unauthorized".to_owned()));
    assert_eq!(
        error.headers,
        [("www-authenticate".to_owned(), expected.to_owned())]
    );
}

pub(super) fn forwarded_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer test-token"),
    );
    headers.insert("x-litellm-api-key", HeaderValue::from_static("test-key"));
    headers
}
