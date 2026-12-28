use betterlite_auth::jwt_claims::decode::unverified_claims;
use betterlite_azure::azure_client_secret::transport::{HttpMethod, HttpReply};
use betterlite_azure::azure_username_password::token::{PasswordTokenError, decode_password_token};
use betterlite_azure::azure_username_password::transport::{HttpRequest, Transport};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, OneOrMany, PickFirst, serde_as};
use std::{fmt, io, io::ErrorKind::InvalidData, sync::Arc};

#[derive(thiserror::Error)]
pub(super) enum GrantError {
    #[error("Azure token endpoint returned HTTP {0}")]
    Rejected(u16),
    #[error("invalid Azure password grant response")]
    Response(#[source] serde_json::Error),
    #[error("invalid Azure identity claims")]
    Claims(#[source] serde_json::Error),
    #[error("invalid Azure error response")]
    InvalidRejection(#[source] Box<PasswordTokenError>),
}

// Serde errors can quote values from the token response.
impl fmt::Debug for GrantError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

#[serde_as]
#[derive(Deserialize, Serialize)]
struct Grant<Token, Identity> {
    access_token: Token,
    #[serde(rename(deserialize = "id_token", serialize = "id_token_claims"))]
    identity: Identity,
    #[serde_as(as = "PickFirst<(_, DisplayFromStr)>")]
    expires_in: i64,
    #[serde_as(as = "Option<PickFirst<(_, DisplayFromStr)>>")]
    refresh_in: Option<i64>,
    #[serde_as(as = "Option<PickFirst<(_, DisplayFromStr)>>")]
    refresh_on: Option<i64>,
    token_type: Option<String>,
    client_info: Option<String>,
}

#[serde_as]
#[derive(Deserialize, Serialize)]
struct Claims {
    #[serde_as(as = "OneOrMany<_>")]
    aud: Vec<String>,
    exp: i64,
    iss: String,
    sub: Option<String>,
    tid: Option<String>,
    preferred_username: Option<String>,
    upn: Option<String>,
}

pub fn password_grant(bytes: &[u8], client: &str) -> io::Result<SecretString> {
    let grant: Grant<SecretString, SecretString> = serde_json::from_slice(bytes)
        .map_err(|source| io::Error::new(InvalidData, GrantError::Response(source)))?;
    let jwt = unverified_claims(grant.identity.expose_secret()).ok_or(InvalidData)?;
    let mut claims = Claims::deserialize(jwt.json)
        .map_err(|source| io::Error::new(InvalidData, GrantError::Claims(source)))?;
    // MSAL accepts an audience list. The Azure account record stores only this client.
    claims.aud.retain(|audience| audience == client);
    claims.aud.truncate(1);
    if claims.aud.is_empty() {
        return Err(io::Error::from(InvalidData));
    }
    let validated = Grant {
        access_token: grant.access_token.expose_secret(),
        identity: claims,
        expires_in: grant.expires_in,
        refresh_in: grant.refresh_in,
        refresh_on: grant.refresh_on,
        token_type: grant.token_type,
        client_info: grant.client_info,
    };
    Ok(SecretString::from(serde_json::to_string(&validated)?))
}

fn rejection(reply: &HttpReply) -> io::Error {
    use PasswordTokenError::AccessTokenMissing;
    let body = reply.body.expose_secret();
    // Serde also accepts positional arrays, but Azure requires an object with an error field.
    match decode_password_token(body.as_bytes()) {
        Err(AccessTokenMissing { error: Some(_), .. }) if body.trim_start().starts_with('{') => {
            io::Error::other(GrantError::Rejected(reply.status))
        }
        Err(source) => io::Error::new(InvalidData, GrantError::InvalidRejection(Box::new(source))),
        Ok(_) => io::Error::from(InvalidData),
    }
}

pub(super) struct Password(pub(super) Arc<dyn Transport>);
impl Transport for Password {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        let mut reply = self.0.send(request)?;
        // The shared provider handles server failures before it reads the OAuth response.
        if request.method == HttpMethod::Post && reply.status < 500 {
            if reply.status >= 400 {
                return Err(rejection(&reply));
            }
            let field = request.form.iter().find(|(key, _)| key == "client_id");
            let (_, client) = field.ok_or(InvalidData)?;
            reply.body = password_grant(reply.body.expose_secret().as_bytes(), client)?;
        }
        Ok(reply)
    }
}
