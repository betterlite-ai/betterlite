#![cfg(test)]

use std::sync::{Arc, PoisonError};

use betterlite_auth::source_auth::{fixtures::admitted_subject, with_explicit_grants_only};
use betterlite_mcp::access::RegistryReads;
use betterlite_mcp::ceilings::live::{AdmissionMarkReads as _, ExpansionReads};
use betterlite_mcp::server_grants::{RegistryGrantReads, ToolGrants};

use super::super::Grants;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

async fn with_documents_server() -> Arc<ServerState> {
    let state = state_for(&empty_config());
    let live = &state.shared.mcp_registry;
    let servers = serde_json::from_str(
        r#"{"docs":{"server_id":"server-1","url":"https://mcp.example.com/mcp","transport":"http"}}"#,
    ).unwrap();
    live.load_servers_from_config(&servers, None).await.unwrap();
    live.parts.tasks.close();
    live.parts.tasks.wait().await;
    live.owners
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .mapping
        .insert("read".to_owned(), "docs".to_owned());
    state
}

#[tokio::test]
async fn grants_and_ceilings_expand_the_same_loaded_server() {
    let grants = Grants::new(&with_documents_server().await);
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    let names = [String::from("docs")];
    let ids = [String::from("server-1")];
    assert_eq!(reads.registry_server_ids().await, ids);
    assert_eq!(
        RegistryReads::expand_permission_list(&reads, &names).unwrap(),
        ids
    );
    assert_eq!(
        RegistryGrantReads::expand_permission_list(&reads, &names).await,
        ids
    );
    assert_eq!(ExpansionReads::expand_permission_list(&reads, &names), ids);
    let tools = ToolGrants::from([("docs".to_owned(), vec!["read".to_owned()])]);
    let expanded = ToolGrants::from([("server-1".to_owned(), vec!["read".to_owned()])]);
    assert_eq!(
        RegistryGrantReads::expand_tool_permissions(&reads, Some(&tools)).await,
        expanded
    );
    assert_eq!(
        ExpansionReads::expand_tool_permissions(&reads, Some(&tools)),
        expanded
    );
    assert_eq!(
        reads.server_id_for_tool("read").unwrap().as_deref(),
        Some("server-1")
    );
}

#[tokio::test]
async fn ceilings_use_the_admitted_subject_marks() {
    let grants = Grants::new(&state_for(&empty_config()));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let reads = &input.policy(&models);
    let subject = admitted_subject(
        serde_json::from_str(r#"{"user_id":"alice"}"#).unwrap(),
        None,
        true,
    )
    .unwrap();
    let marks = reads.admission_marks(&with_explicit_grants_only(subject));
    assert!(marks.admitted_user_subject);
    assert!(marks.explicit_grants_only);
}
