#![cfg(test)]

use std::sync::Arc;

use betterlite_context::local_ttl_cache::credential::CredentialIdentity;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::records::{
    CachedCallMessage, FunctionChunk, ResultMessage, ToolCallChunk, ToolContent, ToolMessage,
};
use super::super::tool_output::{store_tool_calls, tool_call_output_messages};
use super::{ToolCallCaller, ToolCallIdentity, ToolCallStore};
use crate::api::responses_tool_namespaces::records::{CacheWrite, FunctionRecord, ToolCallRecord};

type Identity<'caller> = (
    Option<&'caller str>,
    Option<&'caller str>,
    Option<&'caller str>,
);

fn store() -> ToolCallStore {
    ToolCallStore::new(Arc::new(|| 0.0_f64)).expect("the tool call store builds")
}

fn write(key: &str, name: &str) -> CacheWrite {
    CacheWrite {
        key: key.to_owned(),
        value: ToolCallRecord {
            id: key.to_owned(),
            kind: String::from("function"),
            function: FunctionRecord {
                name: name.to_owned(),
                arguments: Json::Null,
                status: None,
                provider_specific_fields: None,
            },
            provider_specific_fields: None,
        },
    }
}

fn view(store: &ToolCallStore, identity: Identity<'_>) -> Arc<DualLocalCache> {
    store.for_caller(&ToolCallCaller::Authenticated(ToolCallIdentity {
        tenant: identity.0,
        user_id: identity.1,
        team_id: identity.2,
    }))
}

fn anonymous(store: &ToolCallStore) -> Arc<DualLocalCache> {
    store.for_caller(&ToolCallCaller::Unauthenticated)
}

fn read(cache: &DualLocalCache, call_id: &str, output: &str) -> Vec<ResultMessage> {
    let item = IndexMap::from([
        (String::from("call_id"), Json::Text(call_id.to_owned())),
        (String::from("output"), Json::Text(output.to_owned())),
    ]);
    tool_call_output_messages(&item, cache).unwrap()
}

fn tool_message(call_id: &str, output: &str) -> ResultMessage {
    ResultMessage::Tool(ToolMessage {
        role: "tool",
        content: ToolContent::Text(output.to_owned()),
        tool_call_id: call_id.to_owned(),
    })
}

fn replayed_call(call_id: &str, name: &str) -> ResultMessage {
    ResultMessage::CachedCall(CachedCallMessage {
        role: "assistant",
        tool_calls: vec![ToolCallChunk {
            id: call_id.to_owned(),
            kind: String::from("function"),
            function: FunctionChunk {
                name: name.to_owned(),
                arguments: String::new(),
                provider_specific_fields: None,
            },
            index: 0,
            provider_specific_fields: None,
        }],
    })
}

#[test]
fn other_keys_never_read_a_call() {
    let store = store();
    let tenant_a = view(&store, (Some("tenant-a"), None, None));
    let tenant_b = view(&store, (Some("tenant-b"), None, None));
    store_tool_calls(&tenant_a, vec![write("call_1", "lookup")]);
    assert_eq!(
        read(&tenant_b, "call_1", "x"),
        vec![tool_message("call_1", "x")]
    );
    assert_eq!(
        read(&tenant_a, "call_1", "x"),
        vec![
            replayed_call("call_1", "lookup"),
            tool_message("call_1", "x")
        ]
    );
}

#[rstest]
#[case::tenant_beats_user(
    (Some("tenant-a"), Some("user-1"), None),
    (Some("tenant-a"), None, None),
    (None, Some("user-1"), None)
)]
#[case::user_beats_team(
    (None, Some("user-1"), Some("team-1")),
    (None, Some("user-1"), None),
    (None, None, Some("team-1"))
)]
#[case::team_alone(
    (None, None, Some("team-1")),
    (None, None, Some("team-1")),
    (None, None, Some("team-2"))
)]
fn keyless_callers_scope_by_user_then_team(
    #[case] caller_identity: Identity<'_>,
    #[case] same_scope: Identity<'_>,
    #[case] other_scope: Identity<'_>,
) {
    let store = store();
    let caller = view(&store, caller_identity);
    store_tool_calls(&caller, vec![write("call_1", "lookup")]);
    let same = view(&store, same_scope);
    assert_eq!(
        read(&same, "call_1", "x"),
        vec![
            replayed_call("call_1", "lookup"),
            tool_message("call_1", "x")
        ]
    );
    let other = view(&store, other_scope);
    assert_eq!(
        read(&other, "call_1", "x"),
        vec![tool_message("call_1", "x")]
    );
}

#[test]
fn identityless_callers_share_nothing() {
    let store = store();
    let empty = (None, None, None);
    let first = view(&store, empty);
    let second = view(&store, empty);
    assert!(!Arc::ptr_eq(&first.memory, &second.memory));
    store_tool_calls(&first, vec![write("call_1", "lookup")]);
    assert_eq!(
        read(&second, "call_1", "x"),
        vec![tool_message("call_1", "x")]
    );
    let third = view(&store, (Some(""), Some(""), Some("")));
    assert!(!Arc::ptr_eq(&first.memory, &third.memory));
    assert_eq!(
        read(&third, "call_1", "x"),
        vec![tool_message("call_1", "x")]
    );
}

#[test]
fn unauthenticated_callers_share_one_cache() {
    let store = store();
    let first = anonymous(&store);
    let second = anonymous(&store);
    assert!(Arc::ptr_eq(&first.memory, &second.memory));
    store_tool_calls(&first, vec![write("call_1", "lookup")]);
    assert_eq!(
        read(&second, "call_1", "x"),
        vec![
            replayed_call("call_1", "lookup"),
            tool_message("call_1", "x")
        ]
    );
    let authenticated = view(&store, (None, Some("user-1"), None));
    assert_eq!(
        read(&authenticated, "call_1", "x"),
        vec![tool_message("call_1", "x")]
    );
}

#[test]
fn anonymous_callers_cannot_name_a_scoped_entry() {
    let store = store();
    let user = view(&store, (None, Some("alice"), None));
    store_tool_calls(&user, vec![write("call_1", "lookup")]);
    let stored = CredentialIdentity {
        authority: String::from("user"),
        principal: String::from("alice"),
    }
    .cache_key("call_1");
    let anonymous = anonymous(&store);
    assert_eq!(
        read(&anonymous, &stored, "x"),
        vec![tool_message(&stored, "x")]
    );
}

#[test]
fn crafted_call_ids_stay_in_their_scope() {
    let store = store();
    let tenant_a = view(&store, (Some("tenant-a"), None, None));
    let tenant_b = view(&store, (Some("tenant-b"), None, None));
    store_tool_calls(&tenant_a, vec![write("call_1", "lookup")]);
    let stored = CredentialIdentity {
        authority: String::from("key"),
        principal: String::from("tenant-a"),
    }
    .cache_key("call_1");
    assert_eq!(
        read(&tenant_b, &stored, "x"),
        vec![tool_message(&stored, "x")]
    );
}
