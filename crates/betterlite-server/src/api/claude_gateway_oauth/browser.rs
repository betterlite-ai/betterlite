use super::{Gateway, GatewayError};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::claude_gateway_oauth::{ClaudeGatewayOauthResult, Rejection};
// ast-grep-ignore: no-long-names - B10114 exposes the cached selector under its LiteLLM name
use betterlite_server_management::cli_team_grants::selection::selected_cached_cli_sso_team_detail as cached_grant;
use form_urlencoded::Serializer;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tower::ServiceExt as _;

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Poll {
    Pending,
    Ready {
        key: Option<SecretString>,
        teams: Vec<String>,
        team_details: Option<JsonValue>,
    },
}

impl Gateway {
    // The local flow lives inside the public SSO router. Only its poll service can see browser completion.
    pub(super) async fn poll_browser(
        &self,
        grant: &ClaudeGatewayOauthResult,
    ) -> Result<SecretString, GatewayError> {
        let id = &grant.login_id;
        // A path parameter must stay a single literal segment, including before percent decoding.
        if id.is_empty()
            || id
                .bytes()
                .any(|byte| matches!(byte, b'/' | b'?' | b'%' | b'#'))
        {
            return Err(GatewayError::Rejected(Rejection::Expired));
        }
        let path = format!("/sso/cli/poll/{id}");
        let answer = self.poll(&path, &grant.poll_secret).await?;
        let Poll::Ready {
            key: None,
            teams,
            team_details,
        } = answer
        else {
            return answer.access();
        };
        let first = teams.first().ok_or(Rejection::Malformed)?;
        cached_grant(team_details.as_ref(), Some(first))
            .ok_or_else(|| Rejection::UnknownTeam(first.clone()))?;
        let query = Serializer::new(String::new())
            .append_pair("team_id", first)
            .finish();
        self.poll(&format!("{path}?{query}"), &grant.poll_secret)
            .await?
            .access()
    }

    async fn poll(&self, path: &str, secret: &SecretString) -> Result<Poll, GatewayError> {
        let public = self.public.as_ref().ok_or(GatewayError::Unavailable)?;
        let request = Request::get(path)
            .header("x-litellm-cli-poll-secret", secret.expose_secret())
            .body(Body::empty())
            .map_err(|_error| Rejection::Expired)?;
        let Ok(reply) = public.clone().oneshot(request).await;
        match reply.status() {
            StatusCode::OK => {
                let bytes = to_bytes(reply.into_body(), self.limits.max_json_bytes).await?;
                Ok(serde_json::from_slice(&bytes)?)
            }
            StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN => {
                Err(GatewayError::Rejected(Rejection::Expired))
            }
            _ => Err(GatewayError::Unavailable),
        }
    }
}

impl Poll {
    fn access(self) -> Result<SecretString, GatewayError> {
        match self {
            Self::Pending => Err(GatewayError::Rejected(Rejection::Pending)),
            Self::Ready {
                key: Some(access), ..
            } => Ok(access),
            Self::Ready { key: None, .. } => Err(GatewayError::Rejected(Rejection::Malformed)),
        }
    }
}
