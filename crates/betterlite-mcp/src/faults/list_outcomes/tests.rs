#![cfg(test)]

use super::{
    AggregateToolListing, ListCarrier, ListFailure, ListFailureKind, ListFaultCategory,
    SERVER_OUTCOMES_META_KEY, ServerListFault, ServerListOk, ServerOutcome, UpstreamResponseView,
    classify_list_exception, list_failure_carrier, list_fault_http_status, outcome_wire_value,
    upstream_auth_challenge,
};
use rstest::rstest;

#[rstest]
#[case::server(ListFailureKind::ServerList(ServerListFault { tag: ListFaultCategory::Internal, status_code: Some(409) }), ListFaultCategory::Internal, Some(409))]
#[case::auth(ListFailureKind::UpstreamAuth { status: 402 }, ListFaultCategory::AuthRequired, Some(402))]
#[case::forbidden(ListFailureKind::UpstreamAuth { status: 403 }, ListFaultCategory::Forbidden, Some(403))]
#[case::timeout(ListFailureKind::Timeout, ListFaultCategory::Timeout, None)]
#[case::connection(ListFailureKind::Connection, ListFaultCategory::Unreachable, None)]
fn direct_precedence(
    #[case] kind: ListFailureKind,
    #[case] tag: ListFaultCategory,
    #[case] status_code: Option<u16>,
) {
    let failure = ListFailure {
        kind,
        responses: vec![UpstreamResponseView {
            status: 401,
            www_authenticate: Some("wrong".to_owned()),
        }],
    };
    assert_eq!(
        classify_list_exception(&failure),
        ServerListFault { tag, status_code }
    );
}

#[rstest]
#[case::timeout(ListFailureKind::HttpTimeout, ListFaultCategory::Timeout)]
#[case::transport(ListFailureKind::HttpTransport, ListFaultCategory::Unreachable)]
#[case::other(ListFailureKind::Other, ListFaultCategory::Internal)]
fn response_precedence(#[case] kind: ListFailureKind, #[case] tag: ListFaultCategory) {
    let mut failure = ListFailure {
        kind,
        responses: Vec::new(),
    };
    assert_eq!(
        classify_list_exception(&failure),
        ServerListFault {
            tag,
            status_code: None
        }
    );
    assert_eq!(
        list_failure_carrier(&failure, "server", false),
        ListCarrier::ServerList {
            fault: ServerListFault {
                tag,
                status_code: None
            },
            server_name: "server".to_owned()
        }
    );
    failure.responses.push(UpstreamResponseView {
        status: 500,
        www_authenticate: Some("not auth".to_owned()),
    });
    failure.responses.push(UpstreamResponseView {
        status: 502,
        www_authenticate: None,
    });
    assert_eq!(
        classify_list_exception(&failure),
        ServerListFault {
            tag: ListFaultCategory::UpstreamError,
            status_code: Some(500)
        }
    );
    assert_eq!(upstream_auth_challenge(&failure), None);
}

#[rstest]
#[case::unauthorized(401, ListFaultCategory::AuthRequired)]
#[case::forbidden(403, ListFaultCategory::Forbidden)]
fn auth_scan(#[case] status: u16, #[case] tag: ListFaultCategory) {
    let failure = ListFailure {
        kind: ListFailureKind::Other,
        responses: vec![
            UpstreamResponseView {
                status: 500,
                www_authenticate: Some("wrong".to_owned()),
            },
            UpstreamResponseView {
                status,
                www_authenticate: Some("right".to_owned()),
            },
            UpstreamResponseView {
                status: 401,
                www_authenticate: Some("later".to_owned()),
            },
        ],
    };
    assert_eq!(
        upstream_auth_challenge(&failure),
        Some((status, Some("right".to_owned())))
    );
    assert_eq!(
        classify_list_exception(&failure),
        ServerListFault {
            tag,
            status_code: Some(status)
        }
    );
    assert_eq!(
        list_failure_carrier(&failure, "name", false),
        ListCarrier::UpstreamAuth {
            status_code: status,
            www_authenticate: Some("right".to_owned()),
            server_name: "name".to_owned()
        }
    );
    assert_eq!(
        list_failure_carrier(&failure, "name", true),
        ListCarrier::UpstreamAuth {
            status_code: status,
            www_authenticate: None,
            server_name: "name".to_owned()
        }
    );
}

#[rstest]
#[case::auth_default(ListFaultCategory::AuthRequired, None, 401, "auth_required")]
#[case::auth_zero(ListFaultCategory::AuthRequired, Some(0), 401, "auth_required")]
#[case::auth_status(ListFaultCategory::AuthRequired, Some(402), 402, "auth_required")]
#[case::forbidden(ListFaultCategory::Forbidden, Some(401), 403, "forbidden")]
#[case::timeout(ListFaultCategory::Timeout, None, 504, "timeout")]
#[case::unreachable(ListFaultCategory::Unreachable, None, 502, "unreachable")]
#[case::upstream(ListFaultCategory::UpstreamError, Some(503), 502, "upstream_error")]
#[case::internal(ListFaultCategory::Internal, None, 500, "internal")]
fn wire_and_status(
    #[case] tag: ListFaultCategory,
    #[case] status_code: Option<u16>,
    #[case] http: u16,
    #[case] name: &str,
) {
    let fault = ServerListFault { tag, status_code };
    assert_eq!(list_fault_http_status(&fault), http);
    let expected = match status_code {
        Some(status) => format!(r#"{{"status":"{name}","http_status":{status}}}"#),
        None => format!(r#"{{"status":"{name}"}}"#),
    };
    assert_eq!(
        serde_json::to_string(&outcome_wire_value(&ServerOutcome::Fault(fault))).unwrap(),
        expected
    );
}

#[test]
fn success_and_order() {
    let outcome = ServerOutcome::Ok(ServerListOk { tool_count: 7 });
    assert_eq!(
        serde_json::to_string(&outcome_wire_value(&outcome)).unwrap(),
        r#"{"status":"ok","tool_count":7}"#
    );
    let listing = AggregateToolListing {
        tools: vec!["tool"],
        outcomes: vec![("z".to_owned(), outcome.clone()), ("a".to_owned(), outcome)],
    };
    assert_eq!(listing.tools, vec!["tool"]);
    assert_eq!(
        listing
            .outcomes
            .iter()
            .map(|(name, _outcome)| name.as_str())
            .collect::<Vec<_>>(),
        vec!["z", "a"]
    );
    assert_eq!(SERVER_OUTCOMES_META_KEY, "litellm.ai/server_outcomes");
}
