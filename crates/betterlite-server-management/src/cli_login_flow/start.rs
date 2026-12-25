use super::{ALPHABET, Error, Flow, Login, SOURCE, TTL, code_hash};
use crate::sso_pkce::VerifierEntropy;
use axum::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::response::{IntoResponse as _, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::auth_request_policy::ip::{RequestProvenance, request_ip_address};
use betterlite_models::decisions::Extra;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use std::net::SocketAddr;

#[derive(Serialize)]
struct Started<'wire> {
    login_id: &'wire str,
    poll_secret: &'wire str,
    user_code: &'wire str,
    #[serde(skip_serializing_if = "Option::is_none")]
    verification_uri_complete: Option<String>,
    expires_in: u32,
}

pub(super) fn rate_key(request: &Request, forwarded: bool) -> String {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string());
    let header = request.headers().get("x-forwarded-for").map(|value| {
        value
            .as_bytes()
            .iter()
            .copied()
            .map(char::from)
            .collect::<String>()
    });
    let provenance = RequestProvenance {
        client_host: peer.as_deref(),
        forwarded_for: header.as_deref(),
    };
    let ip = request_ip_address(&provenance, forwarded);
    let digest = hash_token(if ip.is_empty() { "unknown" } else { ip });
    format!("cli_sso_session:flow:start_rate_limit:{digest}")
}

fn generate_code(entropy: &dyn VerifierEntropy) -> Result<SecretString, Error> {
    let mut bytes = [0_u8; 8];
    entropy.fill(&mut bytes)?;
    let mut code = String::with_capacity(9);
    for (index, byte) in bytes.iter().enumerate() {
        if index == 4 {
            code.push('-');
        }
        // All 32 symbols have exactly eight preimages in a random byte.
        let symbol = ALPHABET
            .as_bytes()
            .get(usize::from(byte & 31))
            .ok_or(Error::Unavailable)?;
        code.push(char::from(*symbol));
    }
    Ok(SecretString::from(code))
}

fn verification_url(login: &Login, request: &Request, id: &str, code: &str) -> String {
    let root = get_request_root_path(request.extensions(), "");
    let base = RequestHost::read(request.uri(), request.headers()).base_url(&root);
    let route = login
        .urls
        .custom_route_url(&base, &root, "sso/key/generate");
    format!("{route}?source={SOURCE}&key={id}&user_code={code}")
}

pub(super) async fn start(State(login): State<Login>, request: Request) -> Result<Response, Error> {
    let key = rate_key(&request, login.settings.use_x_forwarded_for);
    login.stores.admit(&key).await?;
    let mut id_bytes = [0_u8; 24];
    let mut secret_bytes = [0_u8; 32];
    login.entropy.fill(&mut id_bytes)?;
    login.entropy.fill(&mut secret_bytes)?;
    let id = format!("cli-{}", URL_SAFE_NO_PAD.encode(id_bytes));
    let poll = SecretString::from(URL_SAFE_NO_PAD.encode(secret_bytes));
    let code = generate_code(&login.entropy)?;
    let flow = Flow {
        poll_secret_hash: hash_token(poll.expose_secret()),
        user_code_hash: Some(code_hash(code.expose_secret())),
        browser_complete_token_hash: None,
        sso_complete: false,
        user_code_verified: false,
        session_data: None,
        extra: Extra::new(),
    };
    login.stores.save(&id, &flow).await?;
    let verification_uri_complete = login
        .settings
        .complete_uri
        .then(|| verification_url(&login, &request, &id, code.expose_secret()));
    Ok(Json(Started {
        login_id: &id,
        poll_secret: poll.expose_secret(),
        user_code: code.expose_secret(),
        verification_uri_complete,
        expires_in: TTL,
    })
    .into_response())
}
