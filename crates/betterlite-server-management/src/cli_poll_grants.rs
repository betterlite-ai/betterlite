mod tests;

use crate::cli_login_flow::cache::{DeleteError, Stores};
use crate::cli_login_flow::error::LoginError;
// ast-grep-ignore: no-long-names - B10114 exposes the selector under its LiteLLM name.
use crate::cli_team_grants::selection::selected_cached_cli_sso_team_detail as cached_grant;
use crate::sso_login_entry::response::detail;
use crate::sso_login_entry::state::SharedEntropy;
use axum::extract::{Query, RawPathParams, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::cli_attribution::metadata::poll_attribution_metadata;
use betterlite_auth::session_token_codec::builders::{
    CliSession, SessionTokenCodec, SessionTokenError,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::decisions::Extra;
use betterlite_secrets::error::SecretError;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
enum PollError {
    #[error(transparent)]
    Load(#[from] LoginError),
    #[error("Invalid CLI polling secret")]
    Secret,
    #[error("The user does not belong to this team")]
    Membership,
    #[error("Could not resolve the model grants for this team")]
    Grants,
    #[error("Invalid CLI session data")]
    Session(#[from] serde_json::Error),
    #[error("Could not issue the CLI credential")]
    Mint(#[from] SessionTokenError),
    #[error("Could not consume the CLI login")]
    Delete(#[from] DeleteError),
}

impl IntoResponse for PollError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Load(error) => return error.into_response(),
            Self::Secret | Self::Membership => StatusCode::FORBIDDEN,
            Self::Grants | Self::Session(_) | Self::Mint(_) | Self::Delete(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        detail(status, &self.to_string())
    }
}

struct Poll {
    stores: Stores,
    codec: SessionTokenCodec<SharedEntropy, TracingDiagnostics>,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

impl NonceSource for SharedEntropy {
    fn fill(&self, nonce: &mut [u8]) -> Result<(), SecretError> {
        self.0
            .fill(nonce)
            .map_err(|source| SecretError::Random { source })
    }
}

pub(crate) fn routes(
    stores: Stores,
    config: &Config,
    entropy: SharedEntropy,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
) -> Router {
    let settings = &config.sections.session_token_codec;
    let codec = SessionTokenCodec {
        cipher: StoredCipher {
            settings: config.general_settings.cipher.clone(),
            nonces: entropy,
            diagnostics: TracingDiagnostics,
        },
        max_ui_session_budget: settings.max_ui_session_budget,
        cli_expiration_hours: settings.cli_expiration_hours,
    };
    // Axum otherwise sends HEAD through GET, consuming a credential without delivering it.
    let unsupported = || async {
        (
            [(header::ALLOW, "GET")],
            detail(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed"),
        )
    };
    Router::new()
        .route(
            "/sso/cli/poll/{key_id}",
            get(poll).head(unsupported).fallback(unsupported),
        )
        .with_state(Arc::new(Poll {
            stores,
            codec,
            clock,
        }))
}

#[derive(Deserialize)]
struct Selection {
    team_id: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Reply<'session> {
    Pending,
    Ready {
        user_id: &'session str,
        teams: &'session [String],
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        attribution_metadata: BTreeMap<String, JsonData>,
        #[serde(flatten)]
        outcome: Outcome<'session>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum Outcome<'session> {
    Choose {
        requires_team_selection: bool,
        team_details: JsonValue,
    },
    Issued {
        key: &'session str,
        team_details: Option<JsonValue>,
        team_id: Option<&'session str>,
    },
}

#[derive(Serialize)]
struct Label<'team> {
    team_id: &'team str,
    team_alias: Option<&'team str>,
}

async fn poll(
    State(state): State<Arc<Poll>>,
    params: RawPathParams,
    Query(query): Query<Selection>,
    headers: HeaderMap,
) -> Result<Response, PollError> {
    let id = params
        .iter()
        .find_map(|(name, value)| (name == "key_id").then_some(value))
        .ok_or(LoginError::InvalidId)?;
    let flow = state.stores.load(id).await?;
    let secret = headers
        .get("x-litellm-cli-poll-secret")
        .and_then(|value| value.to_str().ok())
        .map(SecretString::from);
    if !flow.verify_poll_secret(secret.as_ref()) {
        return Err(PollError::Secret);
    }
    let Some(data) = flow
        .session_data
        .filter(|_| flow.sso_complete && flow.user_code_verified)
    else {
        return Ok(Json(Reply::Pending).into_response());
    };
    state.ready(id, data, query.team_id.as_deref()).await
}

fn selection_details(cached: Option<JsonValue>, teams: &[String]) -> Result<JsonValue, PollError> {
    if let Some(details) =
        cached.filter(|value| value.as_array().is_some_and(|items| !items.is_empty()))
    {
        return Ok(details);
    }
    let labels: Vec<_> = teams
        .iter()
        .map(|team_id| Label {
            team_id,
            team_alias: None,
        })
        .collect();
    Ok(serde_json::to_value(labels)?)
}

impl Poll {
    async fn ready(
        &self,
        id: &str,
        data: Extra,
        requested: Option<&str>,
    ) -> Result<Response, PollError> {
        let details = data
            .get("team_details")
            .map(serde_json::to_value)
            .transpose()?;
        let document = serde_json::to_value(data)?;
        let user = LiteLLMUserTable::deserialize(&document)?;
        let attribution_metadata = poll_attribution_metadata(&serde_json::from_value(document)?);
        let token;
        let outcome = match (requested, user.teams.as_slice()) {
            (None, [_, _, ..]) => Outcome::Choose {
                requires_team_selection: true,
                team_details: selection_details(details, &user.teams)?,
            },
            (Some(team), teams) if !teams.iter().any(|member| member == team) => {
                return Err(PollError::Membership);
            }
            (choice, teams) => {
                let team_id = choice.or_else(|| teams.first().map(String::as_str));
                token = self.mint(&user, details.as_ref(), team_id)?;
                self.stores.delete(id).await?;
                Outcome::Issued {
                    key: token.expose_secret(),
                    team_details: details,
                    team_id,
                }
            }
        };
        Ok(Json(Reply::Ready {
            user_id: &user.user_id,
            teams: &user.teams,
            attribution_metadata,
            outcome,
        })
        .into_response())
    }

    fn mint(
        &self,
        user: &LiteLLMUserTable,
        details: Option<&JsonValue>,
        team_id: Option<&str>,
    ) -> Result<SecretString, PollError> {
        let grant = cached_grant(details, team_id).ok_or(PollError::Grants)?;
        let session = CliSession {
            team_id: grant.team_id,
            team_alias: grant.team_alias,
            team_models: grant.team_models,
            team_model_aliases: grant.team_model_aliases,
            max_budget: None,
        };
        Ok(self
            .codec
            .cli_session_token(user, &session, (self.clock)())?)
    }
}
