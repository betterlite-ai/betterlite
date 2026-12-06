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
    Proxy(Box<ProxyException>),
}

// The status and message the outer except's ProxyException and B865's facts both read.
#[derive(Debug)]
pub struct TeamInfoFailure {
    pub status: u16,
    pub message: String,
}

impl<CacheError> TeamInfoError<CacheError>
where
    CacheError: StdError + 'static,
{
    #[must_use]
    pub fn failure(&self) -> TeamInfoFailure {
        match self {
            Self::Proxy(exception) => TeamInfoFailure {
                status: exception
                    .code
                    .parse::<i64>()
                    .ok()
                    .and_then(|code| u16::try_from(code).ok())
                    .unwrap_or(400),
                message: exception.message.clone(),
            },
            Self::DatabaseNotConnected => TeamInfoFailure {
                status: 500,
                message: DATABASE_NOT_CONNECTED.to_owned(),
            },
            Self::MissingTeamId => TeamInfoFailure {
                status: 422,
                message: "Malformed request. No team id passed in.".to_owned(),
            },
            Self::NotFound { team_id } => TeamInfoFailure {
                status: 404,
                message: format!("Team not found, passed team id: {team_id}."),
            },
            Self::Membership(error) => TeamInfoFailure {
                status: error.status(),
                message: membership_message(error),
            },
            Self::Access(_) | Self::Auth(_) | Self::Row(_) | Self::Store(_) | Self::Usage(_) => {
                TeamInfoFailure {
                    status: 400,
                    message: format!("Authentication Error, {self}"),
                }
            }
        }
    }

    // HTTPException detail reaches ProxyException as auth_error at the original status, param "None"
    #[must_use]
    pub fn into_proxy_exception(self) -> ProxyException {
        if let Self::Proxy(exception) = self {
            return *exception;
        }
        if let Self::Membership(MembershipError::Access(error)) = &self {
            if let Some(exception) = error.proxy_exception() {
                return exception;
            }
        }
        let failure = self.failure();
        http_exception_proxy(failure.status, failure.message)
    }

    // The failure span the B865 wrapper emits: the ProxyException the handler raises, not its source.
    #[must_use]
    pub fn facts(&self) -> ExceptionFacts {
        let failure = self.failure();
        let status = Some(failure.status);
        ExceptionFacts {
            class_name: "ProxyException".to_owned(),
            class: None,
            message: Some(failure.message),
            code: None,
            status_code: status,
            response_status_code: status,
            llm_provider: None,
            category: None,
            rate_limit_type: None,
            budget_entity_type: None,
            budget_entity_id: None,
            budget_limit: None,
            budget_spend: None,
            proxy_type: None,
            headers: None,
            response_headers: None,
            litellm_response_headers: None,
            traceback_lines: Vec::new(),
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

fn membership_message(error: &MembershipError) -> String {
    match error {
        MembershipError::OtherTeamKey { .. }
        | MembershipError::AnonymousKey { .. }
        | MembershipError::User { .. } => format!("{error}"),
        // an HTTPException's detail is the message; anything else keeps the generic prefix
        MembershipError::Access(access) => access_message(access),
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
