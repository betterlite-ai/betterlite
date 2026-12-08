#![cfg(test)]
use super::server;
use crate::mcp::ops_auth::HeaderInput;
use crate::mcp::ops_listing::Request;
use crate::mcp::ops_listing::scope::{Scope as _, ScopedAccess};
use crate::mcp::ops_scoping::denial::Denial;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_mcp::access::{AccessScope, ServerAccess};
use betterlite_mcp::allowed_union::{
    CacheValue, GrantSource, ServerUnion, ToolsetCache, ToolsetRow, UnionError, UnionReads,
    UnionSettings,
};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io::Error;

struct Grants;
impl UnionReads for Grants {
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
impl GrantSource for Grants {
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
        ready(Ok(ServerAccess {
            server_ids: vec!["internal".to_owned()],
            scope: AccessScope::Scoped,
        }))
    }
    fn admin_unscoped(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
    ) -> impl Future<Output = Result<bool, UnionError>> + Send {
        ready(Ok(false))
    }
}
impl ToolsetCache for Grants {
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
fn registry() -> ServerRegistry {
    ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        vec![server()],
        Vec::new(),
    )
}
fn caller() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(
            r#"{"user_id":"u","object_permission":{"object_permission_id":"permission","mcp_servers":["internal"]}}"#,
        )
        .unwrap(),
    ))
    .unwrap()
}
fn request<'call>(auth: &'call UserAPIKeyAuth, names: Option<&'call [String]>) -> Request<'call> {
    Request {
        headers: HeaderInput {
            per_server: None,
            fallback: None,
            oauth: None,
            raw: &[],
            auth: Some(auth),
            scope: None,
            diagnostics: None,
        },
        names,
        client_ip: None,
        root_path: "",
        proxy_mode: false,
    }
}
#[tokio::test]
async fn scoped_access_lists_and_denies() {
    let registry = registry();
    let union = ServerUnion {
        settings: UnionSettings::default(),
        registry: &registry,
        reads: Grants,
        grants: Grants,
        cache: Grants,
    };
    let policy = PrefixPolicy::default();
    let access = ScopedAccess {
        union: &union,
        groups: |_name: String| ready(Ok::<_, Error>(Vec::new())),
        permissions: |_id: String, _auth: Option<UserAPIKeyAuth>| {
            ready(Ok::<_, Error>(Some(vec!["read".to_owned()])))
        },
        prefixes: &policy,
        agent_id: None,
        without_agent: None,
    };
    let auth = caller();
    let internal = ["internal".to_owned()];
    let missing = ["missing".to_owned()];
    let all = access.servers(&request(&auth, None)).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all.first().unwrap().fields.server_id, "internal");
    let internal_request = request(&auth, Some(&internal));
    let named = access.servers(&internal_request).await.unwrap();
    assert_eq!(named.len(), 1);
    assert!(matches!(
        access.servers(&request(&auth, Some(&missing))).await,
        Err(Denial::Forbidden { .. })
    ));
    assert_eq!(
        access
            .tools(all.first().unwrap(), Some(&auth))
            .await
            .unwrap(),
        Some(vec!["read".to_owned()])
    );
}
