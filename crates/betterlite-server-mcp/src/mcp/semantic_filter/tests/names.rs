use rstest::rstest;

use super::support::DemoTool;
use crate::mcp::semantic_filter::tool::{name_matches_canonical, tools_by_names};

fn available(names: &[&str]) -> Vec<DemoTool> {
    names
        .iter()
        .map(|name| DemoTool::new(name, "a tool"))
        .collect()
}

fn requested(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn matched_names(tools: &[DemoTool]) -> Vec<&str> {
    tools.iter().map(|tool| tool.name.as_str()).collect()
}

#[test]
fn exact_names_are_returned_in_router_order() {
    let tools = available(&["a", "b", "c"]);
    let matched = tools_by_names(&requested(&["c", "a"]), &tools, "-");
    assert_eq!(matched_names(&matched), vec!["c", "a"]);
}

#[test]
fn suffix_matches_prefer_the_shortest_client_name() {
    let tools = available(&["very-long-client_server-tool", "client_server-tool"]);
    let matched = tools_by_names(&requested(&["server-tool"]), &tools, "-");
    assert_eq!(matched_names(&matched), vec!["client_server-tool"]);
}

#[test]
fn suffix_matches_keep_the_first_of_two_equal_length_names() {
    let tools = available(&["aa_server-tool", "bb_server-tool"]);
    let matched = tools_by_names(&requested(&["server-tool"]), &tools, "-");
    assert_eq!(matched_names(&matched), vec!["aa_server-tool"]);
}

#[test]
fn suffix_matches_accept_a_dash_before_the_canonical_name() {
    let tools = available(&["client-server-tool"]);
    let matched = tools_by_names(&requested(&["server-tool"]), &tools, "-");
    assert_eq!(matched_names(&matched), vec!["client-server-tool"]);
}

#[test]
fn suffix_matches_accept_an_underscore_when_it_is_the_configured_separator() {
    let tools = available(&["client_server_tool", "client-server_tool"]);
    let matched = tools_by_names(&requested(&["server_tool"]), &tools, "_");
    assert_eq!(matched_names(&matched), vec!["client_server_tool"]);
}

#[test]
fn a_canonical_name_without_the_separator_does_not_suffix_match() {
    let tools = available(&["my_search"]);
    let matched = tools_by_names(&requested(&["search"]), &tools, "-");
    assert!(matched.is_empty());
}

#[test]
fn a_client_name_that_does_not_end_with_the_canonical_name_is_skipped() {
    let tools = available(&["server-tool-extra"]);
    let matched = tools_by_names(&requested(&["server-tool"]), &tools, "-");
    assert!(matched.is_empty());
}

#[test]
fn a_client_name_without_a_separator_before_the_canonical_name_is_skipped() {
    let tools = available(&["xserver-tool"]);
    let matched = tools_by_names(&requested(&["server-tool"]), &tools, "-");
    assert!(matched.is_empty());
}

#[test]
fn tools_without_a_name_are_never_matched() {
    let tools = available(&[""]);
    let matched = tools_by_names(&requested(&[""]), &tools, "-");
    assert!(matched.is_empty());
}

#[test]
fn duplicate_names_look_up_the_first_tool() {
    let tools = vec![DemoTool::new("a", "first"), DemoTool::new("a", "second")];
    let matched = tools_by_names(&requested(&["a"]), &tools, "-");
    assert_eq!(matched, vec![tools[0].clone()]);
}

#[test]
fn two_names_that_match_one_tool_return_it_once() {
    let tools = available(&["client_server-tool"]);
    let matched = tools_by_names(
        &requested(&["client_server-tool", "server-tool"]),
        &tools,
        "-",
    );
    assert_eq!(matched, vec![tools[0].clone()]);
}

#[test]
fn a_repeated_name_returns_its_tool_once() {
    let tools = available(&["a"]);
    let matched = tools_by_names(&requested(&["a", "a"]), &tools, "-");
    assert_eq!(matched, vec![tools[0].clone()]);
}

#[test]
fn names_without_a_tool_are_skipped() {
    let tools = available(&["a"]);
    let matched = tools_by_names(&requested(&["missing"]), &tools, "-");
    assert!(matched.is_empty());
}

#[rstest]
#[case::exact("server-tool", "server-tool", "-", true)]
#[case::underscore_prefix("client_server-tool", "server-tool", "-", true)]
#[case::dash_prefix("client-server-tool", "server-tool", "-", true)]
#[case::no_boundary_separator("xserver-tool", "server-tool", "-", false)]
#[case::separator_without_the_suffix("x_zzzz", "ab-c", "-", false)]
#[case::not_a_suffix("server-tool-extra", "server-tool", "-", false)]
#[case::different_canonical("client-server", "server-tool", "-", false)]
#[case::canonical_without_a_separator("my_search", "search", "-", false)]
#[case::canonical_with_an_underscore("client_server_tool", "server_tool", "_", true)]
#[case::underscore_canonical_with_a_dash_prefix("client-server_tool", "server_tool", "_", true)]
#[case::unicode_prefix("\u{e9}_server-tool", "server-tool", "-", true)]
#[case::equal_length_but_different("server-tools", "server-tool", "-", false)]
fn name_matches_canonical_cases(
    #[case] client_name: &str,
    #[case] canonical_name: &str,
    #[case] separator: &str,
    #[case] expected: bool,
) {
    assert_eq!(
        name_matches_canonical(client_name, canonical_name, separator),
        expected
    );
}
