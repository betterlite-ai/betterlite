use std::collections::BTreeMap;
use std::str::FromStr as _;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal::serde::arbitrary_precision;
use serde::Deserialize;

use super::{HISTORY_PATH, HISTORY_WINDOW, compared, seeded_peers};
use crate::model_insights_http::peers::{InsightsPeers, MASTER_KEY};

// newest first; the three 18:00 rows follow request_id descending
const ALL: [&str; 9] = [
    "hist-11",
    "hist-09",
    "hist-07",
    "hist-tie-c",
    "hist-tie-b",
    "hist-tie-a",
    "hist-03",
    "hist-02",
    "hist-01",
];
const INJECTED: [&str; 3] = ["hist-09", "hist-tie-c", "hist-03"];
const HITS: [&str; 6] = [
    "hist-11",
    "hist-07",
    "hist-tie-c",
    "hist-03",
    "hist-02",
    "hist-01",
];

// request id, gateway_injected, cache reads, cache writes and spend as prompt-caching-requests.sql seeds them
const ROWS: [(&str, bool, u64, u64, &str); 9] = [
    ("hist-11", false, 700, 0, "1.25"),
    ("hist-09", true, 0, 0, "0.1875"),
    ("hist-07", false, 100, 0, "0.03125"),
    ("hist-tie-c", true, 350, 0, "0.375"),
    ("hist-tie-b", false, 0, 150, "0.0625"),
    ("hist-tie-a", false, 0, 250, "0.125"),
    ("hist-03", true, 1200, 200, "1.5"),
    ("hist-02", false, 400, 0, "0.25"),
    ("hist-01", false, 600, 0, "0.5"),
];

#[derive(Debug, Deserialize)]
struct Page {
    requests: Vec<Caching>,
    page_size: u64,
    has_more: bool,
    next_cursor: Option<Cursor>,
}

#[derive(Debug, Deserialize)]
struct Caching {
    request_id: String,
    start_time: String,
    gateway_injected: bool,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    #[serde(deserialize_with = "arbitrary_precision::deserialize")]
    spend: Decimal,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    net_savings: Option<Decimal>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct Cursor {
    start_time: String,
    request_id: String,
}

#[derive(Clone, Copy)]
enum History {
    Filtered {
        filter: &'static str,
        ids: &'static [&'static str],
    },
    Paged,
    Empty,
    Offsets,
}

fn expected(ids: &[&str]) -> Vec<(String, bool, u64, u64, Decimal)> {
    ROWS.iter()
        .filter(|row| ids.contains(&row.0))
        .map(|&(id, injected, reads, writes, spend)| {
            let spent = Decimal::from_str(spend).unwrap();
            (id.to_owned(), injected, reads, writes, spent)
        })
        .collect()
}

fn observed(page: &Page) -> Vec<(String, bool, u64, u64, Decimal)> {
    page.requests
        .iter()
        .map(|row| {
            (
                row.request_id.clone(),
                row.gateway_injected,
                row.cache_read_tokens,
                row.cache_creation_tokens,
                row.spend,
            )
        })
        .collect()
}

fn page_at(peers: &InsightsPeers, query: &str, evidence: &str) -> Page {
    let exchange = compared(
        peers,
        &format!("{HISTORY_PATH}?{query}"),
        MASTER_KEY,
        evidence,
    );
    assert_eq!(exchange.litellm.status, 200);
    serde_json::from_value(exchange.litellm.body).unwrap()
}

fn filtered(peers: InsightsPeers, filter: &str, ids: &[&str]) {
    let page = page_at(
        &peers,
        &format!("{HISTORY_WINDOW}{filter}"),
        &format!("history{filter}"),
    );
    peers.close().unwrap();
    assert_eq!(observed(&page), expected(ids));
    assert_eq!((page.page_size, page.has_more), (50, false));
    assert_eq!(page.next_cursor, None);
    let savings: BTreeMap<&str, Option<Decimal>> = page
        .requests
        .iter()
        .map(|row| (row.request_id.as_str(), row.net_savings))
        .collect();
    // the complete usage row saves something, the injected row without usage has no estimate
    assert!(savings["hist-03"].is_some_and(|saved| !saved.is_zero()));
    assert_eq!(savings.get("hist-09").copied().flatten(), None);
}

// the bodies of both peers match on every page, so following one cursor follows each peer's own
fn walked(peers: &InsightsPeers) -> Vec<Page> {
    let mut pages: Vec<Page> = Vec::new();
    let mut cursor = String::new();
    loop {
        assert!(pages.len() < ALL.len());
        let query = format!("{HISTORY_WINDOW}&page_size=2{cursor}");
        let page = page_at(peers, &query, &format!("history-page-{}", pages.len()));
        let next = page.next_cursor.as_ref().map(|following| {
            let time = utf8_percent_encode(&following.start_time, NON_ALPHANUMERIC);
            let id = utf8_percent_encode(&following.request_id, NON_ALPHANUMERIC);
            format!("&cursor_start_time={time}&cursor_request_id={id}")
        });
        pages.push(page);
        let Some(query_tail) = next else {
            break;
        };
        cursor = query_tail;
    }
    pages
}

fn paged(peers: InsightsPeers) {
    let pages = walked(&peers);
    peers.close().unwrap();
    let sizes: Vec<(usize, u64, bool)> = pages
        .iter()
        .map(|page| (page.requests.len(), page.page_size, page.has_more))
        .collect();
    let mut expected_sizes: Vec<(usize, u64, bool)> = vec![(2, 2, true); 4];
    expected_sizes.push((1, 2, false));
    assert_eq!(sizes, expected_sizes);
    for page in pages.iter().filter(|page| page.has_more) {
        let last = page.requests.last().unwrap();
        let from_last = Cursor {
            start_time: last.start_time.clone(),
            request_id: last.request_id.clone(),
        };
        assert_eq!(page.next_cursor.as_ref(), Some(&from_last));
    }
    let collected: Vec<&str> = pages
        .iter()
        .flat_map(|page| page.requests.iter().map(|row| row.request_id.as_str()))
        .collect();
    assert_eq!(collected, ALL);
}

fn empty(peers: InsightsPeers) {
    let query = "start_date=2026-02-01T00:00:00Z&end_date=2026-02-02T00:00:00Z";
    let page = page_at(&peers, query, "history-empty");
    peers.close().unwrap();
    assert!(page.requests.is_empty());
    assert_eq!((page.page_size, page.has_more), (50, false));
    assert_eq!(page.next_cursor, None);
}

// naive dates read as UTC, and offsets that name the same instants select the same rows
fn offsets(peers: InsightsPeers) {
    let utc = page_at(&peers, HISTORY_WINDOW, "history-utc");
    let naive = page_at(
        &peers,
        "start_date=2026-01-10T00:00:00&end_date=2026-01-11T00:00:00",
        "history-naive",
    );
    let shifted = page_at(
        &peers,
        "start_date=2026-01-10T01:00:00%2B01:00&end_date=2026-01-10T19:00:00-05:00",
        "history-offsets",
    );
    peers.close().unwrap();
    assert_eq!(observed(&utc), expected(&ALL));
    assert_eq!(observed(&naive), observed(&utc));
    assert_eq!(observed(&shifted), observed(&utc));
}

#[rstest]
#[case::filter_omitted(History::Filtered { filter: "", ids: &ALL })]
#[case::filter_all(History::Filtered { filter: "&filter=all", ids: &ALL })]
#[case::filter_injected(History::Filtered { filter: "&filter=injected", ids: &INJECTED })]
#[case::filter_hits(History::Filtered { filter: "&filter=hits", ids: &HITS })]
#[case::paged(History::Paged)]
#[case::empty(History::Empty)]
#[case::offsets(History::Offsets)]
fn cache_history_http(#[case] scenario: History) {
    let Some(peers) = seeded_peers() else {
        return;
    };
    match scenario {
        History::Filtered { filter, ids } => filtered(peers, filter, ids),
        History::Paged => paged(peers),
        History::Empty => empty(peers),
        History::Offsets => offsets(peers),
    }
}
