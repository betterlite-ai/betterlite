use super::{Gateway, GatewayError};
use betterlite_auth::session_token_codec::builders::CliSession;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::claude_gateway_oauth::{ClaudeGatewayOauthResult, Rejection};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::decisions::Extra;
use betterlite_server_management::cli_login_flow::TTL;
use betterlite_server_management::cli_team_grants::records::CliSsoTeamDetail;
// ast-grep-ignore: no-long-names - B10114 exposes the cached selector under its LiteLLM name
use betterlite_server_management::cli_team_grants::selection::selected_cached_cli_sso_team_detail as cached_grant;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct Snapshot {
    #[serde(flatten)]
    user: Identity,
    #[serde(default)]
    teams: Vec<String>,
    team_details: Option<JsonValue>,
}

#[derive(Deserialize, Serialize)]
struct Identity {
    user_id: String,
    user_role: UserRole,
    #[serde(default)]
    models: Vec<String>,
}

fn validate(data: Option<Extra>) -> Result<(LiteLLMUserTable, CliSsoTeamDetail), GatewayError> {
    let snapshot: Snapshot = serde_json::to_value(data)
        .and_then(serde_json::from_value)
        .map_err(|error| {
            tracing::warn!(
                category = ?error.classify(),
                "Claude Code gateway login session is malformed"
            );
            Rejection::Malformed
        })?;
    let team_id = snapshot.teams.first().map(String::as_str);
    let grant = cached_grant(snapshot.team_details.as_ref(), team_id)
        .ok_or_else(|| Rejection::UnknownTeam(team_id.unwrap_or_default().to_owned()))?;
    let user = serde_json::from_value(serde_json::to_value(snapshot.user)?)?;
    Ok((user, grant))
}

impl Gateway {
    pub(super) async fn exchange(
        &self,
        grant: ClaudeGatewayOauthResult,
    ) -> Result<SecretString, GatewayError> {
        let id = &grant.login_id;
        let key = format!("cli_sso_session:flow:{id}");
        let access = match &self.stores.redis {
            Some(_) => self.mint(&grant).await?,
            None => self.poll_browser(&grant).await?,
        };
        // Claim only after a successful mint. An unsuccessful poll never spends the login.
        let store = self
            .stores
            .redis
            .as_deref()
            .or(self.stores.local.as_deref())
            .ok_or(GatewayError::Unavailable)?;
        if store.increment(&format!("{key}:claimed"), TTL).await? != 1 {
            return Err(GatewayError::Rejected(Rejection::Expired));
        }
        if let Some(redis) = &self.stores.redis {
            redis.delete(&key).await?;
        }
        Ok(access)
    }

    async fn mint(&self, grant: &ClaudeGatewayOauthResult) -> Result<SecretString, GatewayError> {
        let id = &grant.login_id;
        let flow = self
            .stores
            .load(id)
            .await
            .map_err(|_error| Rejection::Expired)?;
        if !flow.verify_poll_secret(Some(&grant.poll_secret)) {
            return Err(GatewayError::Rejected(Rejection::Expired));
        }
        if !flow.sso_complete || !flow.user_code_verified {
            return Err(GatewayError::Rejected(Rejection::Pending));
        }
        let (user, team) = validate(flow.session_data)?;
        let session = CliSession {
            team_id: team.team_id,
            team_alias: team.team_alias,
            team_models: team.team_models,
            team_model_aliases: team.team_model_aliases,
            max_budget: None,
        };
        Ok(self
            .codec
            .cli_session_token(&user, &session, (self.clock)())?)
    }
}
