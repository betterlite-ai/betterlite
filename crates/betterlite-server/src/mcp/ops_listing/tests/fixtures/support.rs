#![cfg(test)]

use super::{server, tool};
use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::ops_auth::{HeaderInput, PreparedHeaders};
use crate::mcp::ops_listing::Request;
use crate::mcp::ops_listing::backend::{Backend, DiscoveryItems, DiscoveryKind, ServerCall};
use crate::mcp::ops_listing::credentials::{CredentialError, Credentials};
use crate::mcp::ops_listing::scope::Scope;
use crate::mcp::ops_scoping::denial::{Denial, ErrorDetail};
use crate::mcp::ops_scoping::resolution::ScopeError;
use crate::mcp::tool_listing::error::{Failure, ListingError, map_failure};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::allowed_union::UnionError;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::HttpException;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io::{Error, ErrorKind};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::sleep;

#[derive(Clone, Copy)]
pub(super) enum Mode {
    Healthy,
    Http(u16),
    Slow,
    Panic,
}

#[derive(Clone)]
pub(super) struct Fake {
    pub servers: Vec<MCPServer>,
    pub modes: BTreeMap<String, Mode>,
    pub allowed: Option<Vec<String>>,
    pub calls: Arc<Mutex<Vec<String>>>,
    pub exposed: Arc<Mutex<Vec<String>>>,
    pub scope_status: u16,
}

impl Fake {
    pub(super) fn with_allowed(allowed: Option<Vec<String>>) -> Self {
        Self {
            servers: vec![server()],
            modes: BTreeMap::new(),
            allowed,
            calls: Arc::new(Mutex::new(Vec::new())),
            exposed: Arc::new(Mutex::new(Vec::new())),
            scope_status: 200,
        }
    }

    pub(super) fn with_scope_status(scope_status: u16) -> Self {
        Self {
            servers: vec![server()],
            modes: BTreeMap::new(),
            allowed: None,
            calls: Arc::new(Mutex::new(Vec::new())),
            exposed: Arc::new(Mutex::new(Vec::new())),
            scope_status,
        }
    }
}

impl Default for Fake {
    fn default() -> Self {
        Self::with_allowed(None)
    }
}

impl Backend for Fake {
    async fn tools(
        &self,
        call: ServerCall<'_, '_>,
        _context: &mut McpContext,
    ) -> Result<Vec<MCPTool>, ListingError> {
        let id = &call.server.fields.server_id;
        self.calls.lock().unwrap().push(id.clone());
        match self.modes.get(id).copied().unwrap_or(Mode::Healthy) {
            Mode::Healthy => sleep(Duration::from_secs(2)).await,
            Mode::Slow => sleep(Duration::from_secs(20)).await,
            Mode::Panic => panic!("fixture task failure"),
            Mode::Http(status_code) => {
                return Err(map_failure(
                    Failure::Http(HttpException {
                        status_code,
                        detail: "fixture failure".to_owned(),
                        headers: BTreeMap::new(),
                    }),
                    id,
                    false,
                ));
            }
        }
        self.exposed.lock().unwrap().push(id.clone());
        Ok(vec![
            tool(&format!(
                "{}-read",
                call.server.fields.alias.as_deref().unwrap_or(id)
            )),
            tool(&format!(
                "{}-write",
                call.server.fields.alias.as_deref().unwrap_or(id)
            )),
        ])
    }
    fn discover(
        &self,
        kind: DiscoveryKind,
        call: ServerCall<'_, '_>,
    ) -> impl Future<Output = DiscoveryItems> + Send {
        // Boxed so a fixture panic happens when polled, inside the caller's catch_unwind.
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(call.server.fields.server_id.clone());
            assert!(
                !matches!(
                    self.modes.get(&call.server.fields.server_id),
                    Some(Mode::Panic)
                ),
                "fixture discovery failure"
            );
            let mut result = DiscoveryItems::default();
            match kind {
                DiscoveryKind::Prompts => {
                    result.prompts =
                        serde_json::from_str(r#"[{"name":"prefixed","arguments":[]}]"#).unwrap();
                }
                DiscoveryKind::Resources => {
                    result.resources =
                        serde_json::from_str(r#"[{"name":"prefixed","uri":"file:///item"}]"#)
                            .unwrap();
                }
                DiscoveryKind::Templates => {
                    result.templates = serde_json::from_str(
                        r#"[{"name":"prefixed","uriTemplate":"file:///{item}"}]"#,
                    )
                    .unwrap();
                }
            }
            result
        })
    }
    fn exposes(&self, server: &MCPServer, name: &str) -> bool {
        name == "read"
            && self
                .exposed
                .lock()
                .unwrap()
                .contains(&server.fields.server_id)
    }
}
impl Credentials for Fake {
    type Prefetched = ();
    async fn prefetch(&self, _servers: &[MCPServer], _auth: Option<&UserAPIKeyAuth>) {}
    fn resolve(
        &self,
        _server: &MCPServer,
        _auth: Option<&UserAPIKeyAuth>,
        _prefetched: &(),
        _headers: &mut PreparedHeaders,
    ) -> impl Future<Output = Result<(), CredentialError>> + Send {
        ready(Ok(()))
    }
}
impl Scope for Fake {
    type Error = Error;
    fn servers(
        &self,
        request: &Request<'_>,
    ) -> impl Future<Output = Result<Vec<MCPServer>, Denial>> + Send {
        if self.scope_status == 403 {
            return ready(Err(Denial::Forbidden {
                detail: ErrorDetail {
                    error: "denied".to_owned(),
                },
            }));
        }
        if self.scope_status == 500 {
            return ready(Err(Denial::Probe(ScopeError::Permissions(
                UnionError::Failed("offline".to_owned()),
            ))));
        }
        ready(Ok(self
            .servers
            .iter()
            .filter(|record| {
                request
                    .names
                    .is_none_or(|names| names.contains(&record.fields.server_id))
            })
            .cloned()
            .collect()))
    }
    fn tools(
        &self,
        _server: &MCPServer,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<Option<Vec<String>>, Error>> + Send {
        if self.scope_status == 503 {
            return ready(Err(Error::new(
                ErrorKind::ConnectionRefused,
                "permission read failed",
            )));
        }
        ready(Ok(self.allowed.clone()))
    }
}

pub(in crate::mcp::ops_listing::tests) const REQUEST: Request<'static> = Request {
    headers: HeaderInput {
        scope: None,
        per_server: None,
        fallback: None,
        oauth: None,
        raw: &[],
        auth: None,
        diagnostics: None,
    },
    names: None,
    client_ip: None,
    root_path: "",
    proxy_mode: false,
};
