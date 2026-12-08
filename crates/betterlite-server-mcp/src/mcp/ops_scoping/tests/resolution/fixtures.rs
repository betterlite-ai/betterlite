#![cfg(test)]
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::access::{AccessScope, ServerAccess};
use betterlite_mcp::allowed_union::{
    CacheValue, GrantSource, ToolsetCache, ToolsetRow, UnionError, UnionReads,
};
use std::collections::BTreeMap;
use std::future::{Future, ready};

pub(super) struct Fake {
    pub fail: bool,
}
impl UnionReads for Fake {
    fn has_database(&self) -> bool {
        false
    }
    fn submitted_server_ids(
        &self,
        _user_id: &str,
    ) -> impl Future<Output = Result<Vec<String>, UnionError>> + Send {
        ready(Ok(Vec::new()))
    }
    fn toolsets(
        &self,
        _ids: &[String],
        _use_writer: bool,
    ) -> impl Future<Output = Result<Vec<ToolsetRow>, UnionError>> + Send {
        ready(Ok(Vec::new()))
    }
}
impl GrantSource for Fake {
    fn managed_servers(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<Vec<String>, UnionError>> + Send {
        ready(Ok(Vec::new()))
    }
    fn access(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<ServerAccess, UnionError>> + Send {
        ready(if self.fail {
            Err(UnionError::Failed("offline".to_owned()))
        } else {
            Ok(ServerAccess {
                server_ids: vec!["id".to_owned()],
                scope: AccessScope::Scoped,
            })
        })
    }
    fn admin_unscoped(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, UnionError>> + Send {
        ready(Ok(false))
    }
}
impl ToolsetCache for Fake {
    fn get(
        &self,
        _key: &str,
    ) -> impl Future<Output = Result<Option<CacheValue>, UnionError>> + Send {
        ready(Ok(Some(CacheValue::Permissions(BTreeMap::new()))))
    }
    fn set(
        &self,
        _key: &str,
        _value: CacheValue,
        _ttl_secs: u64,
    ) -> impl Future<Output = Result<(), UnionError>> + Send {
        ready(Ok(()))
    }
    fn delete(&self, _key: &str) -> impl Future<Output = Result<(), UnionError>> + Send {
        ready(Ok(()))
    }
}
