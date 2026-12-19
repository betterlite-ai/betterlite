use super::credentials::CredentialError;
use crate::mcp::ops_auth::HeaderError;
use crate::mcp::ops_scoping::denial::Denial;
use crate::mcp::tool_listing::error::ListingError;
use betterlite_mcp::faults::list_outcomes::{ListCarrier, ListFaultCategory, ServerListFault};
use std::error::Error as StdError;

#[derive(Debug, thiserror::Error)]
pub enum OperationsError<Policy>
where
    Policy: StdError + 'static,
{
    #[error(transparent)]
    Scope(#[from] Denial),
    #[error(transparent)]
    Headers(#[from] HeaderError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
    #[error(transparent)]
    Upstream(#[from] ListingError),
    #[error("listing dependency failed")]
    Service(#[source] Policy),
}

impl<Policy: StdError + 'static> OperationsError<Policy> {
    pub(super) const fn fault(&self) -> ServerListFault {
        match self {
            Self::Upstream(ListingError::Failed {
                carrier: ListCarrier::ServerList { fault, .. },
                ..
            }) => *fault,
            Self::Upstream(ListingError::Failed {
                carrier: ListCarrier::UpstreamAuth { status_code, .. },
                ..
            }) => ServerListFault {
                tag: if *status_code == 403 {
                    ListFaultCategory::Forbidden
                } else {
                    ListFaultCategory::AuthRequired
                },
                status_code: Some(*status_code),
            },
            Self::Scope(_) | Self::Headers(_) | Self::Credential(_) | Self::Service(_) => {
                ServerListFault {
                    tag: ListFaultCategory::Internal,
                    status_code: None,
                }
            }
        }
    }
}
