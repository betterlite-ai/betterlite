#![cfg(test)]

use std::collections::BTreeMap;
use std::path::Path;

use betterlite_oracle_runner::routing_mock_scripts::redact_credentials;
use betterlite_postgres_fixture::search_tools::SearchSeed;
use rstest::rstest;
use serde_json::Value;

use crate::OracleError;
use crate::http::Response;
use crate::tests::booted_pair::{boot_pair, capture, provider_requests};
use crate::tests::case_corpus::{decode_corpus_case, replay_case_corpus};

const SIDES: [&str; 2] = ["litellm", "betterlite"];
const DATABASE: &str = "search-parity/database";

#[rstest]
#[case::absent("absent", Ok(None))]
#[case::empty("empty", Ok(Some(SearchSeed::Empty)))]
#[case::catalog("catalog", Ok(Some(SearchSeed::Catalog)))]
#[case::grants("grants", Ok(Some(SearchSeed::Grants)))]
#[case::unknown("unknown-variant", Err(()))]
#[case::map("wrong-type", Err(()))]
#[case::sequence("sequence", Err(()))]
#[case::truncated("truncated", Err(()))]
fn search_case_decode(#[case] file: &str, #[case] expected: Result<Option<SearchSeed>, ()>) {
    let seed = decode_corpus_case("search_case", file)
        .map(|case| case.database.unwrap().seed.search_tools);
    match expected {
        Ok(dataset) => assert_eq!(seed.unwrap(), dataset),
        Err(()) => assert!(matches!(seed, Err(OracleError::CaseParse { .. }))),
    }
}

#[test]
fn replays_the_search_case_corpus() {
    replay_case_corpus("search_case");
}

// the mock stores a credential header as this fingerprint, so a test names the key it expects
fn fingerprint(header: &str, value: &str) -> String {
    let mut headers = BTreeMap::from([(header.to_owned(), value.to_owned())]);
    redact_credentials(&mut headers);
    headers.remove(header).unwrap()
}

// TinyFish carries the key in x-api-key, so these name the tools searched, in order
fn sent_keys(root: &Path, name: &str, side: &str) -> Vec<String> {
    provider_requests(root, name, side)
        .iter()
        .map(|request| request.headers["x-api-key"].clone())
        .collect()
}

fn tinyfish_keys(keys: &[&str]) -> Vec<String> {
    keys.iter()
        .map(|key| fingerprint("x-api-key", key))
        .collect()
}

// two equal failures never pass: the search answered 200 with the reply's results
fn search_results(response: &Response) -> &[Value] {
    assert_eq!(response.status, 200);
    assert_eq!(response.headers["content-type"], "application/json");
    assert_eq!(response.body["object"], "search");
    let results = response.body["results"].as_array().unwrap();
    assert!(!results.is_empty());
    results
}

// sent is (method, path prefix, request count), answered is (first result url, result count)
#[rstest]
#[case::apiserpent("providers/apiserpent", ("GET", "/api/search?", 1), ("https://apiserpent.example.test/rust-async", 1), None)]
#[case::brave("providers/brave", ("GET", "/res/v1/web/search?", 1), ("https://brave.example.test/web", 2), None)]
#[case::dataforseo("providers/dataforseo", ("POST", "/v3/serp/google/organic/live/advanced", 1), ("https://dataforseo.example.test/first", 1), None)]
#[case::duckduckgo("providers/duckduckgo", ("GET", "/?", 1), ("https://duckduckgo.example.test/rust", 2), None)]
#[case::exa_ai("providers/exa-ai", ("POST", "/search", 1), ("https://exa.example.test/neural", 1), None)]
#[case::serper("providers/serper", ("POST", "/search", 1), ("https://serper.example.test/result", 1), None)]
#[case::tavily("providers/tavily", ("POST", "/search", 1), ("https://tavily.example.test/joined", 1), None)]
#[case::you_com("providers/you-com", ("POST", "/v1/search", 1), ("https://you.example.test/web", 2), None)]
#[case::fastcrw("providers/fastcrw", ("POST", "/api/v1/search", 1), ("https://fastcrw.example.test/page", 1), None)]
#[case::firecrawl("providers/firecrawl", ("POST", "/v2/search", 1), ("https://firecrawl.example.test/web", 2), None)]
#[case::linkup("providers/linkup", ("POST", "/v1/search", 1), ("https://linkup.example.test/text", 2), None)]
#[case::searxng("providers/searxng", ("GET", "/search?", 1), ("https://searxng.example.test/page", 1), None)]
#[case::google_pse("providers/google-pse", ("GET", "/customsearch/v1?", 1), ("https://first.example.test/page", 1), None)]
#[case::searchapi("providers/searchapi", ("GET", "/api/v1/search?", 1), ("https://searchapi.example.test/page", 1), None)]
#[case::nimble("providers/nimble", ("POST", "/v2/search", 1), ("https://nimble.example.test/page", 1), None)]
#[case::parallel_ai("providers/parallel-ai", ("POST", "/v1/search", 1), ("https://parallel.example.test/page", 1), None)]
#[case::perplexity("providers/perplexity", ("POST", "/search", 1), ("https://perplexity.example.test/page", 1), None)]
#[case::tinyfish("providers/tinyfish", ("GET", "/v1/search?", 2), ("https://tinyfish.example.test/1", 2), None)]
#[case::config_only_aliases("routing/config-only-aliases", ("POST", "/search", 4), ("https://aliases.example.test/4", 1), Some("Bearer sk-aliases-fixture"))]
#[case::config_precedence("routing/config-precedence", ("POST", "/top/search", 1), ("https://precedence.example.test/top", 1), Some("Bearer sk-precedence-top"))]
#[case::general_settings_tools("routing/general-settings-tools", ("POST", "/search", 1), ("https://general.example.test/page", 1), Some("Bearer sk-general-environment-key"))]
#[case::credentials("routing/credentials", ("POST", "/tool-base/search", 1), ("https://credentials.example.test/tool", 1), Some("Bearer sk-tool-credential"))]
#[case::params("routing/params", ("POST", "/v2/search", 1), ("https://params.example.test/page", 1), Some("Bearer sk-params-fixture"))]
#[case::retry("routing/retry", ("POST", "/search", 2), ("https://retry.example.test/page", 1), Some("Bearer sk-retry-fixture"))]
fn search_provider_http(
    #[case] file: &str,
    #[case] sent: (&str, &str, usize),
    #[case] answered: (&str, usize),
    #[case] authorization: Option<&str>,
) {
    let (folder, name) = file.rsplit_once('/').unwrap();
    let Some(root) = boot_pair(&format!("search-parity/{folder}"), &[name]) else {
        return;
    };
    let tool_key = authorization.map(|value| fingerprint("authorization", value));
    for side in SIDES {
        let answer = capture(root.path(), name, side);
        let found = search_results(&answer);
        assert_eq!(found.len(), answered.1);
        assert_eq!(found[0]["url"], answered.0);
        let requests = provider_requests(root.path(), name, side);
        assert_eq!(requests.len(), sent.2);
        for request in &requests {
            assert_eq!(request.method, sent.0);
            assert!(
                request.path.starts_with(sent.1),
                "{side} sent {}",
                request.path
            );
            if let Some(expected) = &tool_key {
                assert_eq!(&request.headers["authorization"], expected);
            }
        }
    }
}

// the list puts the config-only tool first and the database rows newest first, every key masked
fn assert_merged_catalog(root: &Path, side: &str) {
    let listed = capture(root, "catalog-merge", side);
    assert_eq!(listed.status, 200);
    let tools = listed.body["search_tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    let names: Vec<_> = tools
        .iter()
        .map(|tool| tool["search_tool_name"].as_str())
        .collect();
    assert_eq!(
        names,
        [Some("config-only"), Some("db-only"), Some("shared")]
    );
    let from_config: Vec<_> = tools
        .iter()
        .map(|tool| tool["is_from_config"].as_bool())
        .collect();
    assert_eq!(from_config, [Some(true), Some(false), Some(false)]);
    assert!(tools[0]["search_tool_id"].is_null());
    assert!(tools[0]["created_at"].is_null());
    assert_eq!(tools[1]["search_tool_id"], "search-tool-db-only");
    assert_eq!(tools[2]["search_tool_id"], "search-tool-shared");
    let raw = [
        "sk-tinyfish-config-only",
        "sk-tinyfish-database-only",
        "sk-tinyfish-database-shared",
    ];
    for (tool, key) in tools.iter().zip(raw) {
        assert_ne!(tool["litellm_params"]["api_key"], key);
    }
    let keys = tinyfish_keys(&["sk-tinyfish-database-shared", "sk-tinyfish-config-only"]);
    assert_eq!(sent_keys(root, "catalog-merge", side), keys);
}

// both denials made no provider request; the permitted and the unrestricted key reached the database's shared row
fn assert_grants(root: &Path, side: &str) {
    let keys = tinyfish_keys(&["sk-tinyfish-database-shared", "sk-tinyfish-database-shared"]);
    assert_eq!(sent_keys(root, "grants", side), keys);
    let viewer = capture(root, "grants", side);
    assert_eq!(viewer.status, 200);
    assert_eq!(viewer.body["search_tools"].as_array().unwrap().len(), 3);
}

#[rstest]
#[case::merge("catalog-merge", assert_merged_catalog)]
#[case::grants("grants", assert_grants)]
fn search_catalog_http(#[case] name: &str, #[case] check: fn(&Path, &str)) {
    let Some(root) = boot_pair(DATABASE, &[name]) else {
        return;
    };
    check(root.path(), "litellm");
    check(root.path(), "betterlite");
}

// the created row, then its update, then the config fallback answered the three searches, and the deleted id is gone
fn assert_lifecycle(root: &Path, side: &str) {
    let keys = tinyfish_keys(&[
        "sk-tinyfish-created",
        "sk-tinyfish-updated",
        "sk-tinyfish-config-fallback",
    ]);
    assert_eq!(sent_keys(root, "lifecycle", side), keys);
    let deleted = capture(root, "lifecycle", side);
    assert_eq!(deleted.status, 404);
    assert!(deleted.body["detail"].is_string());
}

// the committed write left the router on the config tool's key
fn assert_router_kept(root: &Path, side: &str) {
    let keys = tinyfish_keys(&["sk-tinyfish-config-kept"]);
    assert_eq!(sent_keys(root, "supported-db-objects", side), keys);
    let answer = capture(root, "supported-db-objects", side);
    assert_eq!(search_results(&answer).len(), 1);
}

#[rstest]
#[case::lifecycle("lifecycle", assert_lifecycle)]
#[case::supported_db_objects("supported-db-objects", assert_router_kept)]
fn search_lifecycle_http(#[case] name: &str, #[case] check: fn(&Path, &str)) {
    let Some(root) = boot_pair(DATABASE, &[name]) else {
        return;
    };
    check(root.path(), "litellm");
    check(root.path(), "betterlite");
}
