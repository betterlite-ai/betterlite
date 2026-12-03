use crate::access::ServerAccess;
use crate::registry::servers::ServerRegistry;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::future::Future;

mod caller;
mod combine;
pub mod open;
pub mod submitted;
mod tests;
pub mod toolsets;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnionSettings {
    pub respects_scope: bool,
    pub toolset_ttl_secs: u64,
}
impl Default for UnionSettings {
    fn default() -> Self {
        Self {
            respects_scope: false,
            toolset_ttl_secs: 60,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum CacheValue {
    Submitted(Vec<String>),
    Permissions(BTreeMap<String, Vec<String>>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolRef {
    pub server_id: String,
    pub tool_name: String,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolsetRow {
    pub tools: Vec<ToolRef>,
}
#[derive(Debug, thiserror::Error)]
pub enum UnionError {
    #[error("{0}")]
    Failed(String),
    #[error("the cached MCP permissions have the wrong shape")]
    CacheShape,
}

pub trait UnionReads: Send + Sync {
    fn has_database(&self) -> bool;
    fn submitted_server_ids(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, UnionError>> + Send;
    fn toolsets(
        &self,
        ids: &[String],
        use_writer: bool,
    ) -> impl Future<Output = Result<Vec<ToolsetRow>, UnionError>> + Send;
}
pub trait GrantSource: Send + Sync {
    fn managed_servers(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<Vec<String>, UnionError>> + Send;
    fn access(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<ServerAccess, UnionError>> + Send;
    fn admin_unscoped(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, UnionError>> + Send;
}
pub trait ToolsetCache: Send + Sync {
    fn get(&self, key: &str)
    -> impl Future<Output = Result<Option<CacheValue>, UnionError>> + Send;
    fn set(
        &self,
        key: &str,
        value: CacheValue,
        ttl_secs: u64,
    ) -> impl Future<Output = Result<(), UnionError>> + Send;
    fn delete(&self, key: &str) -> impl Future<Output = Result<(), UnionError>> + Send;
}
pub struct ServerUnion<'registry, U: UnionReads, G: GrantSource, C: ToolsetCache> {
    pub settings: UnionSettings,
    pub registry: &'registry ServerRegistry,
    pub reads: U,
    pub grants: G,
    pub cache: C,
}
