#![cfg(test)]
use super::super::{
    CacheValue, GrantSource, ServerUnion, ToolRef, ToolsetCache, ToolsetRow, UnionError,
    UnionReads, UnionSettings,
};
use crate::access::{AccessScope, ServerAccess};
use crate::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::fixtures::admitted_subject;
use std::collections::BTreeMap;
use std::future::{Ready, ready};
use std::sync::Mutex;

type Answer<T> = Result<T, UnionError>;

pub(crate) struct Fake {
    pub calls: Mutex<Vec<String>>,
    pub fault: Option<&'static str>,
    pub cached: Option<CacheValue>,
    pub writes: Mutex<Vec<(String, CacheValue, u64)>>,
    pub submitted: Vec<String>,
    pub tools: Vec<ToolsetRow>,
    pub access: ServerAccess,
    pub admin: bool,
    pub no_database: bool,
}
impl Default for Fake {
    fn default() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fault: None,
            cached: None,
            writes: Mutex::new(Vec::new()),
            submitted: strings(&["test-own", "test-closed", "test-gone"]),
            tools: Vec::new(),
            access: ServerAccess {
                server_ids: strings(&["test-grant"]),
                scope: AccessScope::Scoped,
            },
            admin: false,
            no_database: false,
        }
    }
}
impl Fake {
    fn answer<T>(&self, action: &str, detail: &str, value: T) -> Ready<Result<T, UnionError>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{action}:{detail}"));
        ready(if self.fault == Some(action) {
            Err(UnionError::Failed(format!("test-{action}")))
        } else {
            Ok(value)
        })
    }
}
impl UnionReads for Fake {
    fn has_database(&self) -> bool {
        !self.no_database
    }
    async fn submitted_server_ids(&self, user_id: &str) -> Answer<Vec<String>> {
        self.answer("submitted", user_id, self.submitted.clone())
            .await
    }
    async fn toolsets(&self, ids: &[String], use_writer: bool) -> Answer<Vec<ToolsetRow>> {
        self.answer(
            "toolsets",
            &format!("{}:{use_writer}", ids.join(",")),
            self.tools.clone(),
        )
        .await
    }
}
impl GrantSource for Fake {
    async fn managed_servers(&self, _auth: Option<&UserAPIKeyAuth>) -> Answer<Vec<String>> {
        self.answer("managed", "", self.access.server_ids.clone())
            .await
    }
    async fn admin_unscoped(&self, _auth: Option<&UserAPIKeyAuth>) -> Answer<bool> {
        self.answer("admin", "", self.admin).await
    }
    async fn access(&self, _auth: Option<&UserAPIKeyAuth>) -> Answer<ServerAccess> {
        self.answer("access", "", self.access.clone()).await
    }
}
impl ToolsetCache for Fake {
    async fn get(&self, key: &str) -> Answer<Option<CacheValue>> {
        self.answer("get", key, self.cached.clone()).await
    }
    async fn set(&self, key: &str, value: CacheValue, ttl_secs: u64) -> Answer<()> {
        self.writes
            .lock()
            .unwrap()
            .push((key.to_owned(), value, ttl_secs));
        self.answer("set", key, ()).await
    }
    async fn delete(&self, key: &str) -> Answer<()> {
        self.answer("delete", key, ()).await
    }
}
pub(crate) fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().copied().map(str::to_owned).collect()
}
pub(crate) fn auth(json: &str) -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(json).unwrap())).unwrap()
}
pub(crate) fn subject(json: &str) -> UserAPIKeyAuth {
    admitted_subject(serde_json::from_str(json).unwrap(), None, false).unwrap()
}
pub(crate) fn registry() -> ServerRegistry {
    let servers = [
        r#"{"server_id":"test-grant","name":"test-grant","transport":"http"}"#,
        r#"{"server_id":"test-open","name":"test-open","transport":"http","allow_all_keys":true}"#,
        r#"{"server_id":"test-own","name":"test-own","transport":"http","allow_all_keys":true}"#,
        r#"{"server_id":"test-pass","name":"test-pass","transport":"http","auth_type":"true_passthrough"}"#,
        r#"{"server_id":"test-closed","name":"test-closed","transport":"http"}"#,
    ].iter().map(|text| serde_json::from_str(text).unwrap()).collect();
    ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        servers,
        Vec::new(),
    )
}
pub(crate) fn union(registry: &ServerRegistry) -> ServerUnion<'_, Fake, Fake, Fake> {
    ServerUnion {
        settings: UnionSettings::default(),
        registry,
        reads: Fake::default(),
        grants: Fake::default(),
        cache: Fake::default(),
    }
}
pub(crate) fn permissions() -> BTreeMap<String, Vec<String>> {
    BTreeMap::from([(
        "test-own".to_owned(),
        strings(&["test-prefixed_tool", "test-second"]),
    )])
}
pub(crate) fn tool_rows() -> Vec<ToolsetRow> {
    vec![ToolsetRow {
        tools: ["test-prefixed_tool", "test-second", "test-prefixed_tool"]
            .iter()
            .map(|name| ToolRef {
                server_id: "test-own".to_owned(),
                tool_name: (*name).to_owned(),
            })
            .collect(),
    }]
}

use std::io::{self, Write};
use std::sync::{Arc, PoisonError};
use tracing::Subscriber;
use tracing_subscriber::fmt::MakeWriter;
#[derive(Clone, Default)]
pub(crate) struct Logs(Arc<Mutex<Vec<u8>>>);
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
impl<'writer> MakeWriter<'writer> for Logs {
    type Writer = Self;
    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}
impl Logs {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}
pub(crate) fn logs() -> (Logs, impl Subscriber + Send + Sync) {
    let buffer = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(buffer.clone())
        .finish();
    (buffer, subscriber)
}
