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
use serde::de::DeserializeOwned;
use std::future::{Future, ready};
use std::io::{self, Write};
use std::sync::{
    Arc, Mutex, PoisonError,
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
    fn create(
        &self,
        request: &mut ClientRequest<'_>,
        _context: &mut McpContext,
    ) -> impl Future<Output = Result<Self, DiscoveryError>> + Send {
        if matches!(self.failure, Failure::Create) {
            return ready(Err(DiscoveryError::Session(SessionError::Cancelled)));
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
        ready(Ok(self.clone()))
    }
}
impl Connection for Fake {
    fn fingerprint(&self) -> Result<String, DiscoveryError> {
        if matches!(self.failure, Failure::Fingerprint) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        Ok("fingerprint".to_owned())
    }
    fn list_prompts(self) -> impl Future<Output = Result<Vec<Prompt>, DiscoveryError>> + Send {
        ready(self.listing(r#"[{"name":"item","description":"kept"}]"#))
    }
    fn list_resources(self) -> impl Future<Output = Result<Vec<Resource>, DiscoveryError>> + Send {
        ready(self.listing(r#"[{"name":"item","uri":"file:///r"}]"#))
    }
    fn list_templates(
        self,
    ) -> impl Future<Output = Result<Vec<ResourceTemplate>, DiscoveryError>> + Send {
        ready(self.listing(r#"[{"name":"item","uriTemplate":"file:///{id}"}]"#))
    }
    fn get_prompt(
        &mut self,
        request: GetPromptRequestParams,
    ) -> impl Future<Output = Result<GetPromptResult, DiscoveryError>> + Send {
        if matches!(self.failure, Failure::Call) {
            return ready(Err(DiscoveryError::Session(SessionError::Cancelled)));
        }
        self.observed
            .lock()
            .unwrap()
            .push(("prompt".to_owned(), request.name));
        self.observed
            .lock()
            .unwrap()
            .extend(request.arguments.unwrap());
        ready(
            serde_json::from_str(r#"{"messages":[],"description":"result"}"#)
                .map_err(DiscoveryError::from),
        )
    }
    fn read_resource(
        &mut self,
        url: Url,
    ) -> impl Future<Output = Result<ReadResourceResult, DiscoveryError>> + Send {
        if matches!(self.failure, Failure::Call) {
            return ready(Err(DiscoveryError::Session(SessionError::Cancelled)));
        }
        self.observed
            .lock()
            .unwrap()
            .push(("uri".to_owned(), url.to_string()));
        ready(
            serde_json::from_str(r#"{"contents":[{"uri":"file:///r","text":"read"}]}"#)
                .map_err(DiscoveryError::from),
        )
    }
}
impl Fake {
    fn listing<T>(&self, fixture: &str) -> Result<Vec<T>, DiscoveryError>
    where
        T: DeserializeOwned,
    {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if matches!(self.failure, Failure::Call) {
            return Err(DiscoveryError::Session(SessionError::Cancelled));
        }
        Ok(serde_json::from_str(fixture)?)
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
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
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
