#![cfg(test)]

use super::attributing_source;
use crate::access::SourceGrant;
use crate::access::tests::support::{admitted, auth, team_access};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::fixtures::admitted_subject;
use betterlite_auth::source_auth::source_identity;
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn user_wins_and_team_selection_is_lexical() {
    let team = |name: &str| SourceGrant {
        source: UserAPIKeyAuth::construct(AuthInput::Dict(
            serde_json::from_str(&format!(r#"{{"team_id":"{name}"}}"#)).unwrap(),
        ))
        .unwrap(),
        servers: BTreeSet::from(["server".to_owned()]),
    };
    let mut grants = vec![team("z"), team("a")];
    assert_eq!(
        source_identity(&attributing_source(&grants, "server").unwrap().source).team_id,
        Some("a")
    );
    assert!(attributing_source(&grants, "unknown").is_none());
    grants.push(SourceGrant {
        source: UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap(),
        servers: BTreeSet::from(["server".to_owned()]),
    });
    assert!(attributing_source(&grants, "server").is_none());
    assert!(attributing_source(&[], "server").is_none());
}

#[tokio::test]
async fn supplied_grants_skip_reads_but_missing_or_empty_recomputes() {
    let resolver = team_access(&["server"]);
    let subject = admitted(false).await;
    let computed = Box::pin(resolver.admitted_source_grants(&subject, None))
        .await
        .unwrap();
    resolver.reads.0.lock().unwrap().calls.clear();
    let chosen =
        Box::pin(resolver.attributing_source_for_server(&subject, "server", Some(&computed)))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(source_identity(&chosen).team_id, Some("team"));
    assert!(resolver.reads.0.lock().unwrap().calls.is_empty());
    assert!(
        Box::pin(resolver.attributing_source_for_server(&subject, "server", Some(&[])))
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        Box::pin(resolver.attributing_source_for_server(&subject, "server", None))
            .await
            .unwrap()
            .is_some()
    );
    let calls = resolver.reads.0.lock().unwrap().calls.clone();
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.starts_with("roster:"))
            .count(),
        2
    );
}

#[tokio::test]
async fn billing_preserves_auth_except_attributed_team_and_org() {
    let resolver = team_access(&["server"]);
    let subject = admitted(false).await;
    let billed = Box::pin(resolver.billing_auth_for_tool_call(&subject, "tool:server")).await;
    assert_eq!(source_identity(&billed).team_id, Some("team"));
    assert_eq!(source_identity(&billed).org_id, Some("org-team"));
    assert_eq!(source_identity(&billed).user_id, Some("human"));
    let plain = auth(r#"{"team_id":"original","org_id":"original-org"}"#);
    assert_eq!(
        serde_json::to_string(
            &Box::pin(resolver.billing_auth_for_tool_call(&plain, "tool:server")).await
        )
        .unwrap(),
        serde_json::to_string(&plain).unwrap()
    );
}

#[rstest]
#[case::unknown("unknown", r#"{"user_id":"human"}"#, None, None)]
#[case::ungranted("tool:ungranted", r#"{"user_id":"human"}"#, None, None)]
#[case::own("tool:server", r#"{"user_id":"human","object_permission":{"object_permission_id":"own","mcp_servers":["server"]}}"#, None, None)]
#[case::tool_fault("tool:server", r#"{"user_id":"human"}"#, None, Some("tool"))]
#[case::scope_fault("tool:server", r#"{"user_id":"human"}"#, Some("tools"), Some("scope"))]
#[tokio::test]
async fn billing_fallback_preserves_auth(
    #[case] tool: &str,
    #[case] fields: &str,
    #[case] pin: Option<&str>,
    #[case] fault: Option<&str>,
) {
    let resolver = team_access(&["server"]);
    let subject = admitted_subject(
        serde_json::from_str(fields).unwrap(),
        pin.map(str::to_owned),
        true,
    )
    .unwrap();
    resolver.reads.0.lock().unwrap().fault = fault.map(str::to_owned);
    let billed = Box::pin(resolver.billing_auth_for_tool_call(&subject, tool)).await;
    assert_eq!(
        serde_json::to_string(&billed).unwrap(),
        serde_json::to_string(&subject).unwrap()
    );
}

#[test]
fn equal_team_ids_keep_the_first_source() {
    use crate::access::tests::support::{auth, strings};
    let grants = vec![
        SourceGrant {
            source: auth(r#"{"team_id":"team","org_id":"first"}"#),
            servers: strings(&["server"]).into_iter().collect(),
        },
        SourceGrant {
            source: auth(r#"{"team_id":"team","org_id":"second"}"#),
            servers: strings(&["server"]).into_iter().collect(),
        },
    ];
    assert_eq!(
        source_identity(&attributing_source(&grants, "server").unwrap().source).org_id,
        Some("first")
    );
}
