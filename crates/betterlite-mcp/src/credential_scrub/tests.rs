#![cfg(test)]

use super::{EgressHeaders, is_gateway_admission_credential, scrub_gateway_admission_credentials};
use rstest::rstest;
use std::collections::BTreeMap;

#[rstest]
#[case::session("llm_session_x")]
#[case::session_refresh("llm_srefresh_x")]
#[case::bridge("llm_env_x")]
#[case::bridge_refresh("llm_refresh_x")]
fn shape_gateway(#[case] token: &str) {
    assert!(is_gateway_admission_credential(Some(token)));
    assert!(is_gateway_admission_credential(Some(&format!(
        "bEaReR {token}"
    ))));
}

#[rstest]
#[case::none(None)]
#[case::empty(Some(""))]
#[case::plain(Some("upstream"))]
#[case::bearer(Some("Bearer upstream"))]
#[case::embedded(Some("prefix-llm_env_x"))]
fn shape_upstream(#[case] token: Option<&str>) {
    assert!(!is_gateway_admission_credential(token));
}

#[rstest]
#[case::admitted(true, "Bearer upstream", true)]
#[case::gateway(false, "Bearer llm_env_x", true)]
#[case::upstream(false, "Bearer upstream", false)]
fn scrub_contexts(#[case] admitted: bool, #[case] authorization: &str, #[case] drop_oauth: bool) {
    let plain = BTreeMap::from([("Authorization".to_owned(), "Bearer upstream".to_owned())]);
    let input = EgressHeaders {
        oauth2_headers: BTreeMap::from([
            ("Authorization".to_owned(), authorization.to_owned()),
            ("extra".to_owned(), "keep".to_owned()),
        ]),
        raw_headers: vec![
            ("aUtHoRiZaTiOn".to_owned(), authorization.to_owned()),
            ("any".to_owned(), "Bearer llm_srefresh_x".to_owned()),
            ("repeat".to_owned(), "one".to_owned()),
            ("repeat".to_owned(), "two".to_owned()),
        ],
        mcp_auth_header: Some("Bearer llm_refresh_x".to_owned()),
        mcp_server_auth_headers: BTreeMap::from([
            ("keep".to_owned(), plain.clone()),
            ("empty".to_owned(), BTreeMap::new()),
            (
                "drop".to_owned(),
                BTreeMap::from([("any".to_owned(), "llm_session_x".to_owned())]),
            ),
            (
                "mixed".to_owned(),
                BTreeMap::from([
                    ("bad".to_owned(), "llm_env_x".to_owned()),
                    ("good".to_owned(), "upstream".to_owned()),
                ]),
            ),
        ]),
    };
    let result = scrub_gateway_admission_credentials(admitted, input.clone());
    assert_eq!(
        result.oauth2_headers,
        if drop_oauth {
            BTreeMap::new()
        } else {
            input.oauth2_headers
        }
    );
    let mut raw = vec![
        ("repeat".to_owned(), "one".to_owned()),
        ("repeat".to_owned(), "two".to_owned()),
    ];
    if !drop_oauth {
        raw.insert(0, ("aUtHoRiZaTiOn".to_owned(), authorization.to_owned()));
    }
    assert_eq!(result.raw_headers, raw);
    assert_eq!(result.mcp_auth_header, None);
    assert_eq!(
        result.mcp_server_auth_headers,
        BTreeMap::from([
            ("keep".to_owned(), plain),
            (
                "mixed".to_owned(),
                BTreeMap::from([("good".to_owned(), "upstream".to_owned())])
            )
        ])
    );
}

#[rstest]
#[case::none(None)]
#[case::plain(Some("upstream"))]
fn scrub_keeps_plain_mcp(#[case] value: Option<&str>) {
    let input = EgressHeaders {
        oauth2_headers: BTreeMap::new(),
        raw_headers: Vec::new(),
        mcp_auth_header: value.map(str::to_owned),
        mcp_server_auth_headers: BTreeMap::new(),
    };
    assert!(scrub_gateway_admission_credentials(false, input.clone()) == input);
}
