#![cfg(test)]

mod ancillary;
mod resolution;

use super::tools::{apply_display_names, filter_tools, resolve_display_name, tool_name_matches};
use super::{filter_servers, server_answers_to};
use crate::mcp::catalog_guard::types::MCPTool;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use rstest::rstest;
use std::collections::BTreeMap;
use std::future::ready;
use std::io::Error;

fn server() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"id","name":"not-a-prefix","transport":"http","alias":"my-server","server_name":"Long Name","short_prefix":"AbC","access_groups":["group"]}"#).unwrap()
}
fn tool(name: &str) -> MCPTool {
    let mut result: MCPTool = serde_json::from_str(
        r#"{"name":"seed","description":"kept","inputSchema":{"type":"object"}}"#,
    )
    .unwrap();
    result.name = name.to_owned();
    result
}

#[rstest]
#[case::id("ID", true)]
#[case::name_not_prefix("not-a-prefix", false)]
#[case::unknown("unknown", false)]
#[case::empty("", false)]
#[case::short("abc", true)]
#[case::name("long name", true)]
#[case::alias("MY-SERVER", true)]
fn answers_to_known_names(#[case] name: &str, #[case] matches: bool) {
    assert_eq!(
        server_answers_to(&server(), name, &PrefixPolicy::default()),
        matches
    );
}

#[rstest]
#[case::bare("read", "read", true)]
#[case::prefixed_tool("my-server-read", "read", true)]
#[case::prefixed_filter("read", "Long_Name-read", true)]
#[case::different_prefix("other-read", "read", false)]
#[case::case_sensitive("Read", "read", false)]
#[case::boundary("my-serverx-read", "read", false)]
fn tool_matches_owner(#[case] name: &str, #[case] filter: &str, #[case] matches: bool) {
    assert_eq!(
        tool_name_matches(
            name,
            &[filter.to_owned()],
            &server(),
            &PrefixPolicy::default()
        ),
        matches
    );
}

#[test]
fn openapi_names_are_normalized() {
    let mut record = server();
    record.fields.spec_path = Some("spec.yaml".to_owned());
    assert!(!tool_name_matches(
        "other",
        &["get_pet".to_owned()],
        &record,
        &PrefixPolicy::default()
    ));
    assert!(tool_name_matches(
        "my-server-Get Pet",
        &["get_pet".to_owned()],
        &record,
        &PrefixPolicy::default()
    ));
}

#[rstest]
#[case::unset(None, None, false, vec!["read", "write"])]
#[case::empty(Some(vec![]), Some(vec![]), false, vec!["read", "write"])]
#[case::allow(Some(vec!["read"]), None, false, vec!["read"])]
#[case::deny(None, Some(vec!["read"]), false, vec!["write"])]
#[case::both(Some(vec!["read"]), Some(vec!["read"]), false, vec![])]
#[case::enforced_empty(Some(vec![]), None, true, vec![])]
#[case::enforced_missing(None, None, true, vec![])]
fn filters_tools(
    #[case] allowed: Option<Vec<&str>>,
    #[case] denied: Option<Vec<&str>>,
    #[case] enforced: bool,
    #[case] expected: Vec<&str>,
) {
    let mut record = server();
    record.fields.allowed_tools =
        allowed.map(|names| names.into_iter().map(str::to_owned).collect());
    record.fields.disallowed_tools =
        denied.map(|names| names.into_iter().map(str::to_owned).collect());
    record.fields.mcp_info = Some(
        serde_json::from_str(&format!(r#"{{"tool_allowlist_enforced":{enforced}}}"#)).unwrap(),
    );
    let mut tools = vec![tool("read"), tool("write")];
    filter_tools(&mut tools, &record, &PrefixPolicy::default());
    assert_eq!(tools, expected.into_iter().map(tool).collect::<Vec<_>>());
}

#[test]
fn display_names_round_trip() {
    let mut record = server();
    record.fields.tool_name_to_display_name = Some(BTreeMap::from([
        ("read".to_owned(), "Read data".to_owned()),
        ("my-server-".to_owned(), "Empty suffix".to_owned()),
    ]));
    let mut tools = vec![tool("my-server-read"), tool("write"), tool("my-server-")];
    apply_display_names(&mut tools, &record, &PrefixPolicy::default());
    assert_eq!(
        tools,
        vec![tool("Read data"), tool("write"), tool("Empty suffix")]
    );
    assert_eq!(
        resolve_display_name("Read data", &[record.clone()], &PrefixPolicy::default()),
        "my-server-read"
    );
    assert_eq!(
        resolve_display_name("unknown", &[record], &PrefixPolicy::default()),
        "unknown"
    );
}

#[test]
fn duplicate_display_uses_smallest() {
    let mut record = server();
    record.fields.tool_name_to_display_name =
        Some(serde_json::from_str(r#"{"z":"Shared","a":"Shared"}"#).unwrap());
    assert_eq!(
        resolve_display_name("Shared", &[record], &PrefixPolicy::default()),
        "my-server-a"
    );
}

#[test]
fn display_uses_first_server() {
    let mut first = server();
    first.fields.tool_name_to_display_name =
        Some(BTreeMap::from([("z".to_owned(), "Shared".to_owned())]));
    let mut second = first.clone();
    second.fields.alias = Some("other".to_owned());
    assert_eq!(
        resolve_display_name("Shared", &[first, second], &PrefixPolicy::default()),
        "my-server-z"
    );
    let mut tools = vec![tool("read")];
    apply_display_names(&mut tools, &server(), &PrefixPolicy::default());
    assert_eq!(tools, vec![tool("read")]);
}

#[rstest]
#[case::absent(None, vec!["id"])]
#[case::empty(Some(vec![]), vec![])]
#[case::unknown(Some(vec!["no"]), vec![])]
#[case::direct(Some(vec!["MY-SERVER"]), vec!["id"])]
#[case::group(Some(vec!["group"]), vec!["id"])]
#[case::mixed(Some(vec!["no", "group", "id"]), vec!["id"])]
#[case::failed_group(Some(vec!["failure"]), vec![])]
#[tokio::test]
async fn scopes_fail_closed(#[case] names: Option<Vec<&str>>, #[case] expected: Vec<&str>) {
    let scope = names.map(|items| items.into_iter().map(str::to_owned).collect::<Vec<_>>());
    let result = filter_servers(
        scope.as_deref(),
        vec![server()],
        &PrefixPolicy::default(),
        |group| {
            ready(match group.as_str() {
                "group" => Ok(vec!["unavailable".to_owned(), "id".to_owned()]),
                "failure" => Err(Error::other("lookup failed")),
                _ => Ok(Vec::new()),
            })
        },
    )
    .await;
    assert_eq!(
        result
            .iter()
            .map(|record| record.fields.server_id.as_str())
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn exact_names_and_policy() {
    let record = server();
    let policy = PrefixPolicy {
        separator: "::".to_owned(),
        short_prefix_enabled: true,
    };
    assert!(server_answers_to(&record, "MY-SERVER", &policy));
    assert!(!server_answers_to(&record, "missing", &policy));
    assert!(tool_name_matches(
        "AbC::read",
        &["read".to_owned()],
        &record,
        &policy
    ));
    assert!(!tool_name_matches(
        "AbC-read",
        &["read".to_owned()],
        &record,
        &policy
    ));
}

#[test]
fn display_preserves_empty_names() {
    let mut record = server();
    record.fields.tool_name_to_display_name =
        Some(BTreeMap::from([("read".to_owned(), String::new())]));
    let mut tools = vec![tool("read"), tool("other")];
    apply_display_names(&mut tools, &record, &PrefixPolicy::default());
    assert_eq!(tools, vec![tool(""), tool("other")]);
    assert_eq!(
        resolve_display_name("", &[record], &PrefixPolicy::default()),
        "my-server-read"
    );
    assert_eq!(
        resolve_display_name("unchanged", &[server()], &PrefixPolicy::default()),
        "unchanged"
    );
}
