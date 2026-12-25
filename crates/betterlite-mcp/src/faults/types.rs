use serde::{Deserialize, Serialize};

pub const MAX_WIRE_FIELD_CHARS: usize = 500;
pub const GATEWAY_CREDENTIAL_CODES: [&str; 2] = ["invalid_client", "unauthorized_client"];
pub const GATEWAY_CAPABILITY_CODES: [&str; 1] = ["invalid_target"];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    GatewayStored,
    CallerSupplied,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportedCode {
    ServerError,
    TemporarilyUnavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefusalStatus {
    Unauthorized,
    Forbidden,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpstreamOAuthFault {
    CallerRejected {
        code: String,
        description: Option<String>,
        error_uri: Option<String>,
    },
    GatewayRejected {
        code: String,
    },
    UpstreamReported {
        code: ReportedCode,
    },
    ProtocolFault {
        note: String,
    },
    RegistrationRefused {
        status: RefusalStatus,
    },
}

mod tests;
