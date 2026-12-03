#![cfg(test)]
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::access::{AccessScope, ServerAccess};
use betterlite_mcp::allowed_union::{
    CacheValue, GrantSource, ToolsetCache, ToolsetRow, UnionError, UnionReads,
};
use std::collections::BTreeMap;

pub(super) struct Fake {
    pub fail: bool,
}
impl UnionReads for Fake {
    fn has_database(&self) -> bool {
        false
    }
    async fn submitted_server_ids(&self, _user_id: &str) -> Result<Vec<String>, UnionError> {
        Ok(Vec::new())
    }
    async fn toolsets(
        &self,
        _ids: &[String],
        _use_writer: bool,
    ) -> Result<Vec<ToolsetRow>, UnionError> {
        Ok(Vec::new())
    }
}
impl GrantSource for Fake {
    async fn managed_servers(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> Result<Vec<String>, UnionError> {
        Ok(Vec::new())
    }
    async fn access(&self, _auth: Option<&UserAPIKeyAuth>) -> Result<ServerAccess, UnionError> {
        if self.fail {
            Err(UnionError::Failed("offline".to_owned()))
        } else {
            Ok(ServerAccess {
                server_ids: vec!["id".to_owned()],
                scope: AccessScope::Scoped,
            })
        }
    }
    async fn admin_unscoped(&self, _auth: Option<&UserAPIKeyAuth>) -> Result<bool, UnionError> {
        Ok(false)
    }
}
impl ToolsetCache for Fake {
    async fn get(&self, _key: &str) -> Result<Option<CacheValue>, UnionError> {
        Ok(Some(CacheValue::Permissions(BTreeMap::new())))
    }
    async fn set(&self, _key: &str, _value: CacheValue, _ttl_secs: u64) -> Result<(), UnionError> {
        Ok(())
    }
    async fn delete(&self, _key: &str) -> Result<(), UnionError> {
        Ok(())
    }
}
