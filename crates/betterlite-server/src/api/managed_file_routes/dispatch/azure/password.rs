use self::GrantError::Rejected;
use super::{Arc, AzureHttp, SecretString};
use betterlite_auth::jwt_claims::decode::unverified_claims;
use betterlite_azure::azure_client_secret::transport::{HttpMethod, HttpReply};
use betterlite_azure::azure_username_password::transport::{HttpRequest, Transport};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_server_passthrough::passthrough_reply::parts::header_map;
use fancy_regex::Regex;
use http::{HeaderValue, Method, header::CONTENT_TYPE};
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_with::{DisplayFromStr, OneOrMany, PickFirst, serde_as};
use std::{collections::BTreeMap, fmt, io, io::ErrorKind::InvalidData, time::Duration};
#[derive(thiserror::Error)]
pub(super) enum GrantError {
    #[error("Azure token endpoint returned HTTP {0}")]
    Rejected(u16),
    #[error("invalid Azure password grant response")]
    Response(#[source] serde_json::Error),
    #[error("invalid Azure identity claims")]
    Claims(#[source] serde_json::Error),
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
    let audience = claims.aud.into_iter().find(|value| value == client);
    claims.aud = vec![audience.ok_or(InvalidData)?];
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
fn rejected(reply: &UpstreamResponse) -> io::Result<bool> {
    // Azure defaults to JSON without a type and retries it after XML decoding fails.
    let pattern =
        r"(?i)^\s*(?:(?:application|text)/(?:[a-z0-9+.-]+\+)?json|[^;]*xml[^;]*)\s*(?:;|$)";
    let header = reply.headers.get(CONTENT_TYPE);
    let text = header.map_or(Ok(""), HeaderValue::to_str);
    let mime = text.map_err(io::Error::other)?;
    let matches = Regex::new(pattern).and_then(|types| types.is_match(mime));
    if !mime.is_empty() && !matches.map_err(io::Error::other)? {
        return Ok(false);
    }
    let fields = serde_json::from_slice::<BTreeMap<String, IgnoredAny>>(&reply.body)
        .map_err(|source| io::Error::new(InvalidData, GrantError::Response(source)))?;
    Ok(fields.contains_key("error") && !fields.contains_key("access_token"))
}
pub(crate) struct Password<Http>(pub(crate) Arc<Http>);
impl Transport for Password<AzureHttp> {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        if request.method == HttpMethod::Get {
            return self.0.send(request);
        }
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.extend_pairs(&request.form);
        let post = OutboundRequest {
            method: Method::POST,
            url: request.url.parse().map_err(io::Error::other)?,
            query: request.query.clone(),
            headers: header_map(&request.headers).map_err(io::Error::other)?,
            body: RequestBody::Bytes {
                content_type: HeaderValue::from_static("application/x-www-form-urlencoded"),
                data: form.finish().into_bytes(),
            },
            deadline: Duration::from_secs(30),
        };
        let send = self.0.client.send_buffered(post);
        let reply = self.0.runtime.block_on(send).map_err(io::Error::other)?;
        let status = reply.status;
        let body = match status {
            500.. => SecretString::from(String::from_utf8(reply.body).map_err(io::Error::other)?),
            400..500 if rejected(&reply)? => return Err(io::Error::other(Rejected(status))),
            400..500 => return Err(io::Error::from(InvalidData)),
            _ => {
                let field = request.form.iter().find(|(key, _)| key == "client_id");
                let (_, client) = field.ok_or(InvalidData)?;
                password_grant(&reply.body, client)?
            }
        };
        Ok(HttpReply { status, body })
    }
}
