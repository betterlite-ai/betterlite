use betterlite_mcp::bridge_credentials::envelope_keys_from_master_key;
use betterlite_mcp::bridge_mint::error::{
    BridgeMintError, mint_error_from_failure, mint_error_from_rejection, refresh_error_from_failure,
};
use betterlite_mcp::bridge_mint::finish::{
    BridgeMintReady, BridgeTokenResponse as _, finish_bridge_mint,
};
use betterlite_mcp::bridge_mint::grant::{
    TokenResponse, UpstreamGrantRejection, grant_from_token_response, upstream_refresh_credential,
};
use betterlite_mcp::bridge_mint::lifetime::{
    LifetimeValue, UpstreamLifetime, classify_upstream_lifetime,
};
use betterlite_mcp::envelope::{EnvelopeIdentity, models::SubjectType};
use betterlite_mcp::gateway_dcr::oauth_error::OauthErrorResponse as _;
use betterlite_mcp::gateway_dcr::ports::ReloadUserFailure;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_secrets::secret_codec::OsNonces;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::json;
mod tests;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    ClassifyLifetime {
        values: Vec<Option<LifetimeValue>>,
    },
    GrantFromResponse {
        responses: Vec<TokenResponse>,
    },
    RefreshCredential {
        responses: Vec<TokenResponse>,
    },
    ErrorResponse {
        errors: Vec<BridgeMintError>,
    },
    LiftFailure,
    Finish {
        response: TokenResponse,
        now: DateTime<Utc>,
    },
}
pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        match input {
            Input::ClassifyLifetime { values } => Ok(json!(
                values
                    .iter()
                    .map(|value| match classify_upstream_lifetime(value.as_ref()) {
                        UpstreamLifetime::Seconds(seconds) => json!(seconds),
                        UpstreamLifetime::Expired => json!("expired"),
                        UpstreamLifetime::Unspecified => json!("unspecified"),
                    })
                    .collect::<Vec<_>>()
            )),
            Input::GrantFromResponse { responses } => Ok(json!(grants(responses))),
            Input::RefreshCredential { responses } => Ok(json!(refreshes(responses))),
            Input::ErrorResponse { errors } => Ok(json!(
                errors
                    .iter()
                    .map(|error| {
                        let oauth = error.to_oauth_error();
                        json!({"status":oauth.status,"body":oauth.body()})
                    })
                    .collect::<Vec<_>>()
            )),
            Input::LiftFailure => Ok(json!(lifts())),
            Input::Finish { response, now } => finish(response, *now),
        }
    }
}
fn grants(responses: &[TokenResponse]) -> impl Serialize {
    responses.iter().map(|response| match grant_from_token_response(response) {
        Ok(grant) => json!({"access_token":grant.access_token.expose_secret(),"token_type":grant.token_type,"refresh_token":null,"scope":grant.scope,"expires_in":grant.expires_in}),
        Err(UpstreamGrantRejection::NoAccessToken) => json!("no_access_token"),
        Err(UpstreamGrantRejection::ExpiredLifetime) => json!("expired_lifetime"),
    }).collect::<Vec<_>>()
}
fn refreshes(responses: &[TokenResponse]) -> impl Serialize {
    responses.iter().map(|response| match upstream_refresh_credential(response) {
        Some(credential) => json!({"refresh_token":credential.refresh_token.expose_secret(),"scope":credential.scope,"expires_in":credential.expires_in}),
        None => json!(null),
    }).collect::<Vec<_>>()
}
fn lifts() -> impl Serialize {
    let failures = [
        ReloadUserFailure::NoActiveKey,
        ReloadUserFailure::Unavailable,
        ReloadUserFailure::Faulted,
        ReloadUserFailure::Unresolvable,
    ];
    let results: Vec<_> = failures.iter().map(|failure| json!({"mint":mint_error_from_failure(*failure),"refresh":refresh_error_from_failure(*failure)})).collect();
    json!({"failures":results,"rejections":[mint_error_from_rejection(UpstreamGrantRejection::NoAccessToken),mint_error_from_rejection(UpstreamGrantRejection::ExpiredLifetime)]})
}
fn finish(response: &TokenResponse, now: DateTime<Utc>) -> HelperResult {
    let keys = envelope_keys_from_master_key(&SecretString::from("oracle-bridge-master"))
        .or_value_error()?;
    let ready = BridgeMintReady {
        identity: EnvelopeIdentity {
            server_id: "server".to_owned(),
            subject_type: SubjectType::UserId,
            subject: "user".to_owned(),
        },
        keys,
    };
    match finish_bridge_mint(&ready, "server", response, now, &OsNonces) {
        Ok(body) => Ok(serde_json::to_value(body.body())?),
        Err(error) => Ok(json!(error)),
    }
}
