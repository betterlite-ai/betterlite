use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::error_body::denial_response;
use jsonwebtoken::errors::Error as JwtError;
use serde::Serialize;
use thiserror::Error;

use super::input::Issue;
use crate::password_login::error::{LoginError, rejection};
use crate::password_policy::error::{ERROR_TYPE, PARAM, PasswordError, STATUS};
use crate::password_policy::hashing::HashError;
use crate::user_update::error::{UpdateDetail, UserUpdateError};

#[derive(Debug, Error)]
pub enum OnboardingError {
    #[error(
        "Master Key not set for Proxy. Please set Master Key to use Admin UI. Set `LITELLM_MASTER_KEY` in .env or set general_settings:master_key in config.yaml.  https://docs.litellm.ai/docs/proxy/virtual_keys. If set, use `--detailed_debug` to debug issue."
    )]
    NoMaster,
    #[error("invite_link is required")]
    MissingQuery,
    #[error("database unavailable")]
    NoDatabase,
    #[error("Invitation link does not exist in db.")]
    NotFound,
    #[error("Invitation link has expired.")]
    Expired,
    #[error("Invitation link has already been used.")]
    Used,
    #[error("User does not exist in db.")]
    NoUser,
    #[error(
        "Invalid invitation link. The user id submitted does not match the user id this link is attached to. Got={given}, Expected={stored}"
    )]
    WrongUser { given: String, stored: String },
    #[error("Missing onboarding session for invitation link.")]
    Missing,
    #[error("Invalid onboarding session for invitation link.")]
    Invalid,
    #[error("Invalid onboarding session for invitation link.")]
    Verify(#[source] JwtError),
    #[error("token signing failed")]
    Sign(#[source] JwtError),
    #[error("the invitation lookup failed")]
    Database(#[from] DbError),
    #[error("the invited user could not be read")]
    Lookup(#[from] DbError<RowDecodeError>),
    #[error("the updated user could not be decoded")]
    Decode(#[from] RowDecodeError),
    #[error("the invitation write failed")]
    Write(#[from] tokio_postgres::Error),
    #[error("invalid caller identity")]
    Caller(#[from] AuthError),
    #[error(transparent)]
    Password(#[from] PasswordError),
    #[error("password hashing failed")]
    Hash(#[from] HashError),
    #[error("onboarding session creation failed")]
    Mint(#[source] Box<LoginError>),
    #[error("token expiry is out of range")]
    Overflow,
}

#[derive(Serialize)]
pub(super) struct Detail<T> {
    pub(super) detail: T,
}

#[derive(Serialize)]
struct Message {
    error: String,
}

fn detail(status: StatusCode, error: String) -> Response {
    let body = Detail {
        detail: Message { error },
    };
    (status, Json(body)).into_response()
}

pub(super) fn mint_failure(error: &OnboardingError) -> Response {
    if let OnboardingError::Mint(source) = error
        && let LoginError::User(UserUpdateError::Http {
            status,
            detail: reason,
        }) = source.as_ref()
    {
        let code = StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return match reason {
            UpdateDetail::Text(text) => (code, Json(Detail { detail: text })).into_response(),
            UpdateDetail::Error(text) => detail(code, text.clone()),
        };
    }
    detail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to create onboarding session. Please retry the invitation link.".to_owned(),
    )
}

impl IntoResponse for OnboardingError {
    fn into_response(self) -> Response {
        match self {
            Self::MissingQuery => {
                let issue = Issue {
                    kind: "missing",
                    loc: vec!["query", "invite_link"],
                    msg: "Field required",
                };
                let body = Detail {
                    detail: vec![issue],
                };
                (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
            }
            Self::NoMaster => denial_response(&rejection(500, "master_key", &self.to_string())),
            Self::NoDatabase => detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                CommonProxyErrors::DbNotConnectedError.as_str().to_owned(),
            ),
            Self::Password(policy) => {
                let mut exception = rejection(i64::from(STATUS), PARAM, &policy.to_string());
                ERROR_TYPE.clone_into(&mut exception.error_type);
                denial_response(&exception)
            }
            Self::NotFound
            | Self::Expired
            | Self::Used
            | Self::NoUser
            | Self::WrongUser { .. }
            | Self::Missing
            | Self::Invalid
            | Self::Verify(_) => detail(StatusCode::UNAUTHORIZED, self.to_string()),
            Self::Mint(_) => mint_failure(&self),
            Self::Database(_)
            | Self::Lookup(_)
            | Self::Decode(_)
            | Self::Write(_)
            | Self::Caller(_)
            | Self::Hash(_)
            | Self::Sign(_)
            | Self::Overflow => {
                tracing::error!("Onboarding failed: {self}");
                detail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error".to_owned(),
                )
            }
        }
    }
}
