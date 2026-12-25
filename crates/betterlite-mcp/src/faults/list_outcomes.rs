use serde::{Deserialize, Serialize};

pub const SERVER_OUTCOMES_META_KEY: &str = "litellm.ai/server_outcomes";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ListFaultCategory {
    AuthRequired,
    Forbidden,
    Timeout,
    Unreachable,
    UpstreamError,
    Internal,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ServerListFault {
    pub tag: ListFaultCategory,
    pub status_code: Option<u16>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServerListOk {
    pub tool_count: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ServerOutcome {
    Ok(ServerListOk),
    Fault(ServerListFault),
}

#[derive(Clone, Debug)]
pub struct AggregateToolListing<Tool> {
    pub tools: Vec<Tool>,
    pub outcomes: Vec<(String, ServerOutcome)>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct UpstreamResponseView {
    pub status: u16,
    pub www_authenticate: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ListFailureKind {
    ServerList(ServerListFault),
    UpstreamAuth { status: u16 },
    Timeout,
    Connection,
    HttpTimeout,
    HttpTransport,
    Other,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ListFailure {
    pub kind: ListFailureKind,
    pub responses: Vec<UpstreamResponseView>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ListCarrier {
    UpstreamAuth {
        status_code: u16,
        www_authenticate: Option<String>,
        server_name: String,
    },
    ServerList {
        fault: ServerListFault,
        server_name: String,
    },
}

#[must_use]
pub fn upstream_auth_challenge(failure: &ListFailure) -> Option<(u16, Option<String>)> {
    failure
        .responses
        .iter()
        .find(|response| matches!(response.status, 401 | 403))
        .map(|response| (response.status, response.www_authenticate.clone()))
}

const fn auth_fault(status: u16) -> ServerListFault {
    let tag = if status == 403 {
        ListFaultCategory::Forbidden
    } else {
        ListFaultCategory::AuthRequired
    };
    ServerListFault {
        tag,
        status_code: Some(status),
    }
}

#[must_use]
pub fn classify_list_exception(failure: &ListFailure) -> ServerListFault {
    let tag = match &failure.kind {
        ListFailureKind::ServerList(fault) => return *fault,
        ListFailureKind::UpstreamAuth { status } => return auth_fault(*status),
        ListFailureKind::Timeout => {
            return ServerListFault {
                tag: ListFaultCategory::Timeout,
                status_code: None,
            };
        }
        ListFailureKind::Connection => {
            return ServerListFault {
                tag: ListFaultCategory::Unreachable,
                status_code: None,
            };
        }
        ListFailureKind::HttpTimeout => ListFaultCategory::Timeout,
        ListFailureKind::HttpTransport => ListFaultCategory::Unreachable,
        ListFailureKind::Other => ListFaultCategory::Internal,
    };
    if let Some((status, _challenge)) = upstream_auth_challenge(failure) {
        return auth_fault(status);
    }
    if let Some(response) = failure.responses.first() {
        return ServerListFault {
            tag: ListFaultCategory::UpstreamError,
            status_code: Some(response.status),
        };
    }
    ServerListFault {
        tag,
        status_code: None,
    }
}

#[must_use]
pub fn list_failure_carrier(
    failure: &ListFailure,
    server_name: &str,
    suppress_challenge: bool,
) -> ListCarrier {
    match upstream_auth_challenge(failure) {
        Some((status_code, challenge)) => ListCarrier::UpstreamAuth {
            status_code,
            www_authenticate: if suppress_challenge { None } else { challenge },
            server_name: server_name.to_owned(),
        },
        None => ListCarrier::ServerList {
            fault: classify_list_exception(failure),
            server_name: server_name.to_owned(),
        },
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum OutcomeWireValue {
    Ok {
        status: &'static str,
        tool_count: usize,
    },
    Fault {
        status: ListFaultCategory,
        #[serde(skip_serializing_if = "Option::is_none")]
        http_status: Option<u16>,
    },
}

#[must_use]
pub const fn outcome_wire_value(outcome: &ServerOutcome) -> OutcomeWireValue {
    match outcome {
        ServerOutcome::Ok(success) => OutcomeWireValue::Ok {
            status: "ok",
            tool_count: success.tool_count,
        },
        ServerOutcome::Fault(fault) => OutcomeWireValue::Fault {
            status: fault.tag,
            http_status: fault.status_code,
        },
    }
}

#[must_use]
pub fn list_fault_http_status(fault: &ServerListFault) -> u16 {
    match fault.tag {
        ListFaultCategory::AuthRequired => fault
            .status_code
            .filter(|status| *status != 0)
            .unwrap_or(401),
        ListFaultCategory::Forbidden => 403,
        ListFaultCategory::Timeout => 504,
        ListFaultCategory::Unreachable | ListFaultCategory::UpstreamError => 502,
        ListFaultCategory::Internal => 500,
    }
}

mod tests;
