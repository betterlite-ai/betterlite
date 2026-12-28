use betterlite_auth::jwt_claims::decode::unverified_claims;
use betterlite_azure::azure_client_secret::transport::{HttpMethod, HttpReply};
use betterlite_azure::azure_username_password::transport::{HttpRequest, Transport};
use betterlite_openai::openai_base_config::Object;
use secrecy::{ExposeSecret as _, SecretString};
use std::{io, sync::Arc};

#[derive(Debug, thiserror::Error)]
#[error("Azure token endpoint returned HTTP {0}")]
pub(super) struct Rejected(pub(super) u16);

#[derive(serde::Deserialize)]
struct Identity {
    id_token: SecretString,
    #[serde(flatten)]
    fields: Object,
}
pub(super) struct Password(pub(super) Arc<dyn Transport>);
impl Transport for Password {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        let mut reply = self.0.send(request)?;
        if request.method == HttpMethod::Post {
            if reply.status >= 400 {
                return Err(io::Error::other(Rejected(reply.status)));
            }
            // MSAL supplies identity metadata to the shared grant decoder. Only the access token authenticates the DELETE.
            let mut token: Identity = serde_json::from_str(reply.body.expose_secret())?;
            let jwt = token.id_token.expose_secret();
            let claims = unverified_claims(jwt).ok_or(io::ErrorKind::InvalidData)?;
            token
                .fields
                .insert("id_token_claims".to_owned(), claims.json);
            reply.body = SecretString::from(serde_json::to_string(&token.fields)?);
        }
        Ok(reply)
    }
}
