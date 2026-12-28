use betterlite_auth::jwt_claims::decode::unverified_claims;
use betterlite_azure::azure_client_secret::transport::{HttpMethod, HttpReply};
use betterlite_azure::azure_username_password::token::{PasswordTokenError, decode_password_token};
use betterlite_azure::azure_username_password::transport::{HttpRequest, Transport};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use serde_with::{OneOrMany, serde_as};
use std::{fmt, io, io::ErrorKind::InvalidData, sync::Arc};

#[derive(Debug, thiserror::Error)]
#[error("Azure token endpoint returned HTTP {0}")]
pub(super) struct Rejected(pub(super) u16);

#[derive(thiserror::Error)]
enum GrantError {
    #[error("invalid Azure password grant response")]
    Response(#[source] serde_json::Error),
    #[error("invalid Azure identity claims")]
    Claims(#[source] serde_json::Error),
    #[error("invalid Azure error response")]
    Rejection(#[source] Box<PasswordTokenError>),
}

// Serde errors can quote values from the token response.
impl fmt::Debug for GrantError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Seconds {
    Integer(i64),
    Text(String),
}

#[derive(Deserialize, Serialize)]
struct Grant {
    #[serde(skip_serializing)]
    access_token: SecretString,
    #[serde(skip_serializing)]
    id_token: SecretString,
    expires_in: Seconds,
    refresh_in: Option<Seconds>,
    refresh_on: Option<Seconds>,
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

#[derive(Serialize)]
struct Validated<'grant> {
    access_token: &'grant str,
    id_token_claims: Claims,
    #[serde(flatten)]
    metadata: &'grant Grant,
}

pub fn password_grant(bytes: &[u8], client: &str) -> io::Result<SecretString> {
    let grant: Grant = serde_json::from_slice(bytes)
        .map_err(|source| io::Error::new(InvalidData, GrantError::Response(source)))?;
    let jwt = unverified_claims(grant.id_token.expose_secret()).ok_or(InvalidData)?;
    let mut claims = Claims::deserialize(jwt.json)
        .map_err(|source| io::Error::new(InvalidData, GrantError::Claims(source)))?;
    // MSAL accepts an audience list. The Azure account record stores only this client.
    claims.aud.retain(|audience| audience == client);
    claims.aud.truncate(1);
    if claims.aud.is_empty() {
        return Err(io::Error::from(InvalidData));
    }
    let validated = Validated {
        access_token: grant.access_token.expose_secret(),
        id_token_claims: claims,
        metadata: &grant,
    };
    Ok(SecretString::from(serde_json::to_string(&validated)?))
}

fn rejection(reply: &HttpReply) -> io::Error {
    let body = reply.body.expose_secret();
    // Serde also accepts positional arrays, but Azure requires an object with an error field.
    match decode_password_token(body.as_bytes()) {
        Err(PasswordTokenError::AccessTokenMissing { error: Some(_), .. })
            if body.trim_start().starts_with('{') =>
        {
            io::Error::other(Rejected(reply.status))
        }
        Err(source) => io::Error::new(InvalidData, GrantError::Rejection(Box::new(source))),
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
            let (_, client) = request
                .form
                .iter()
                .find(|(key, _)| key == "client_id")
                .ok_or(InvalidData)?;
            reply.body = password_grant(reply.body.expose_secret().as_bytes(), client)?;
        }
        Ok(reply)
    }
}
