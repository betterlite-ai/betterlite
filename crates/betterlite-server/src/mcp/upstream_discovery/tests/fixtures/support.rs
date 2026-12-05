#![cfg(test)]
use super::super::{
    Discovery, DiscoveryError, Lists,
    client::{ClientFactory, Connection},
};
use crate::mcp::upstream_auth::{Headers, RawHeaders};
use crate::mcp::upstream_client::{Caller, ClientRequest};
use betterlite_config::sections::mcp_discovery::Settings;
use betterlite_core::api::mcp_client_resources::types::{
    GetPromptRequestParams, GetPromptResult, Prompt, ReadResourceResult, Resource, ResourceTemplate,
};
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::discovery_slots::clock::TokioClock;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use secrecy::ExposeSecret as _;
use std::io::{self, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use url::Url;

#[derive(Clone, Copy)]
pub(super) enum Failure {
    None,
    Create,
    Fingerprint,
    Call,
}
#[derive(Clone)]
pub(super) struct Fake {
    pub calls: Arc<AtomicUsize>,
    pub failure: Failure,
    pub observed: Arc<Mutex<Vec<(String, String)>>>,
}
impl ClientFactory for Fake {
    type Client = Self;
    fn skip_blocked_stdio(&self, server: &MCPServer, kind: &str) -> bool {
        self.observed
            .lock()
            .unwrap()
            .push(("kind".to_owned(), kind.to_owned()));
        server.fields.url.is_none()
    }
    async fn create(
        &self,
        request: &mut ClientRequest<'_>,
        _context: &mut McpContext,
    ) -> Result<Self, DiscoveryError> {
        if matches!(self.failure, Failure::Create) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        self.observed.lock().unwrap().extend(
            request
                .extra_headers
                .iter()
                .map(|(key, value)| (key.clone(), value.expose_secret().to_owned())),
        );
        if let Some(environment) = request.stdio_env.take() {
            self.observed.lock().unwrap().extend(
                environment
                    .iter()
                    .map(|(name, value)| (format!("env/{name}"), value.expose_secret().to_owned())),
            );
        }
        if let Some(subject) = &request.subject_token {
            self.observed
                .lock()
                .unwrap()
                .push(("subject".to_owned(), subject.expose_secret().to_owned()));
        }
        Ok(self.clone())
    }
}
impl Connection for Fake {
    fn fingerprint(&self) -> Result<String, DiscoveryError> {
        if matches!(self.failure, Failure::Fingerprint) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        Ok("fingerprint".to_owned())
    }
    async fn list_prompts(&mut self) -> Result<Vec<Prompt>, DiscoveryError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if matches!(self.failure, Failure::Call) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        Ok(serde_json::from_str(
            r#"[{"name":"item","description":"kept"}]"#,
        )?)
    }
    async fn list_resources(&mut self) -> Result<Vec<Resource>, DiscoveryError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if matches!(self.failure, Failure::Call) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        Ok(serde_json::from_str(
            r#"[{"name":"item","uri":"file:///r"}]"#,
        )?)
    }
    async fn list_templates(&mut self) -> Result<Vec<ResourceTemplate>, DiscoveryError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if matches!(self.failure, Failure::Call) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        Ok(serde_json::from_str(
            r#"[{"name":"item","uriTemplate":"file:///{id}"}]"#,
        )?)
    }
    async fn get_prompt(
        &mut self,
        request: GetPromptRequestParams,
    ) -> Result<GetPromptResult, DiscoveryError> {
        if matches!(self.failure, Failure::Call) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        self.observed
            .lock()
            .unwrap()
            .push(("prompt".to_owned(), request.name));
        self.observed
            .lock()
            .unwrap()
            .extend(request.arguments.unwrap());
        Ok(serde_json::from_str(
            r#"{"messages":[],"description":"result"}"#,
        )?)
    }
    async fn read_resource(&mut self, url: Url) -> Result<ReadResourceResult, DiscoveryError> {
        if matches!(self.failure, Failure::Call) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        self.observed
            .lock()
            .unwrap()
            .push(("uri".to_owned(), url.to_string()));
        Ok(serde_json::from_str(
            r#"{"contents":[{"uri":"file:///r","text":"read"}]}"#,
        )?)
    }
}
pub(super) fn manager(failure: Failure) -> Discovery<Fake> {
    Discovery {
        clients: Fake {
            calls: Arc::new(AtomicUsize::new(0)),
            failure,
            observed: Arc::new(Mutex::new(Vec::new())),
        },
        lists: Lists::new(&Settings::default(), Arc::new(TokioClock)).unwrap(),
        prefixes: PrefixPolicy::default(),
    }
}
pub(super) fn server(extra: &str) -> MCPServer {
    serde_json::from_str(&format!(r#"{{"server_id":"s","name":"sample","server_name":"My Server","transport":"http","url":"https://upstream.test/mcp"{extra}}}"#)).unwrap()
}
pub(super) fn request<'call>(
    server: &'call MCPServer,
    headers: &'call RawHeaders,
) -> ClientRequest<'call> {
    ClientRequest {
        server,
        mcp_auth_header: None,
        extra_headers: Headers::new(),
        stdio_env: None,
        subject_token: None,
        caller: Caller {
            auth: None,
            raw_headers: headers,
            client_ip: None,
            root_path: "",
        },
        protocol_override: None,
    }
}

#[derive(Clone, Default)]
pub(super) struct Logs(pub Arc<Mutex<Vec<u8>>>);
impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub(super) fn capture() -> (tracing::Dispatch, Logs) {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    (tracing::Dispatch::new(subscriber), logs)
}
