use std::collections::BTreeMap;
use std::error::Error as StdError;

use betterlite_auth::model_budget_values::spend_reads::error::SpendReadError;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_base::team_access::error::TeamAccessError;

use super::access::MembershipError;
use super::source::{DATABASE_NOT_CONNECTED, TeamInfoRowError, TeamInfoStoreError};

// Every failure the endpoint's two catches can raise, mapped the way LiteLLM's outer except maps it.
#[derive(Debug, thiserror::Error)]
pub enum TeamInfoError<CacheError>
where
    CacheError: StdError + 'static,
{
    #[error("database not connected")]
    DatabaseNotConnected,
    #[error("malformed request: no team id passed in")]
    MissingTeamId,
    #[error("team not found, passed team id: {team_id}")]
    NotFound { team_id: String },
    #[error(transparent)]
    Membership(#[from] MembershipError),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Auth(#[from] AuthError),
    #[error(transparent)]
    Row(#[from] TeamInfoRowError),
    #[error(transparent)]
    Store(#[from] TeamInfoStoreError),
    #[error(transparent)]
    Usage(#[from] SpendReadError<CacheError>),
    #[error(transparent)]
    Proxy(ProxyException),
}

impl<CacheError> TeamInfoError<CacheError>
where
    CacheError: StdError + 'static,
{
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::DatabaseNotConnected => 500,
            Self::MissingTeamId => 422,
            Self::NotFound { .. } => 404,
            Self::Membership(error) => error.status(),
            Self::Proxy(exception) => exception
                .code
                .parse::<i64>()
                .ok()
                .and_then(|code| u16::try_from(code).ok())
                .unwrap_or(400),
            Self::Access(_) | Self::Auth(_) | Self::Row(_) | Self::Store(_) | Self::Usage(_) => 400,
        }
    }

    #[must_use]
    pub fn proxy_message(&self) -> String {
        match self {
            Self::Proxy(exception) => exception.message.clone(),
            Self::DatabaseNotConnected => DATABASE_NOT_CONNECTED.to_owned(),
            Self::MissingTeamId => "Malformed request. No team id passed in.".to_owned(),
            Self::NotFound { team_id } => format!("Team not found, passed team id: {team_id}."),
            Self::Membership(error) => match error {
                MembershipError::OtherTeamKey { .. }
                | MembershipError::AnonymousKey { .. }
                | MembershipError::User { .. } => format!("{error}"),
                // an HTTPException's detail is the message; anything else keeps the generic prefix
                MembershipError::Access(access) => access_message(access),
            },
            Self::Access(_) | Self::Auth(_) | Self::Row(_) | Self::Store(_) | Self::Usage(_) => {
                format!("Authentication Error, {self}")
            }
        }
    }

    // HTTPException detail reaches ProxyException as auth_error at the original status, param "None"
    #[must_use]
    pub fn into_proxy_exception(self) -> ProxyException {
        match self {
            Self::Proxy(exception) => exception,
            // a team member permission failure is already a ProxyException LiteLLM rethrows
            Self::Membership(MembershipError::Access(error)) => match error.proxy_exception() {
                Some(exception) => exception,
                None => http_exception_proxy(error.status().unwrap_or(400), access_message(&error)),
            },
            other => http_exception_proxy(other.status(), other.proxy_message()),
        }
    }

    // The failure span the B865 wrapper emits: the ProxyException the handler raises, not its source.
    #[must_use]
    pub fn facts(&self) -> ExceptionFacts {
        let status = Some(self.status());
        ExceptionFacts {
            class_name: "ProxyException".to_owned(),
            message: Some(self.proxy_message()),
            status_code: status,
            response_status_code: status,
            ..ExceptionFacts::default()
        }
    }

    // The outer except's traceback: the mapped error followed by every source it keeps.
    #[must_use]
    pub fn traceback(&self) -> String {
        let mut lines = vec![format!("{self}")];
        let mut source = self.source();
        while let Some(error) = source {
            lines.push(format!("{error}"));
            source = error.source();
        }
        lines.join("\n")
    }
}

fn access_message(error: &TeamAccessError) -> String {
    match error.status() {
        Some(_) => error.to_string(),
        None => format!("Authentication Error, {error}"),
    }
}

fn http_exception_proxy(status: u16, message: String) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: ProxyErrorTypes::AuthError.to_string(),
        param: Some("None".to_owned()),
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}
