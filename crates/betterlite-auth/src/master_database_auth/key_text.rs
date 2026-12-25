use secrecy::{ExposeSecret as _, SecretString};
use tracing::warn;

use betterlite_db::key_user_writes::hash::hash_token;

use crate::auth_context_sources::sso::abbreviate_api_key;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_validation::errors as validation_errors;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::resolved_key::credential::is_jwt;

use super::errors;
use super::ports::{MasterDatabaseDependencies, PresentedCredential};

// the hint appends to the invalid-prefix message only when JWT auth is off and the key is structurally a JWT
const JWT_AUTH_DISABLED_HINT: &str = " This key has the structure of a JWT, but JWT auth is not enabled on this proxy, so it was treated as a virtual key. Set `enable_jwt_auth: true` under `general_settings` in your proxy config to authenticate with JWTs.";

// the resolved token and the key text the later expiry check abbreviates: the hash for an sk- key
pub(super) struct ResolvedKey {
    pub(super) token: UserAPIKeyAuth,
    pub(super) presented: SecretString,
}

// the uncached path: mask-check the prefix, hash an sk- key once, and resolve through the identity store
pub(super) async fn resolve_key(
    deps: &MasterDatabaseDependencies<'_>,
    presented: &PresentedCredential,
) -> Result<ResolvedKey, Box<AuthFailure>> {
    let key = match presented {
        PresentedCredential::Text(key) => key,
        PresentedCredential::NonString(kind) => {
            let shown = format!("<class '{kind}'>");
            warn!(key_type = %shown, "Key is not a string");
            return Err(Box::new(validation_errors::other(format!(
                "object of type '{kind}' has no len()"
            ))));
        }
        PresentedCredential::Missing => {
            warn!(key_type = "None", "Key is not a string");
            return Err(Box::new(validation_errors::other(
                "object of type 'NoneType' has no len()".to_owned(),
            )));
        }
    };
    let text = key.expose_secret();
    if !text.starts_with("sk-") {
        return Err(Box::new(errors::invalid_prefix(prefix_message(
            text,
            deps.enable_jwt_auth,
        ))));
    }
    let abbreviated = abbreviate_api_key(key, deps.validation.minimum_custom_key_length);
    let hashed = hash_token(text);
    match deps.resolver.resolve(&hashed).await {
        Ok(token) => Ok(ResolvedKey {
            token,
            presented: SecretString::from(hashed),
        }),
        Err(failure) => Err(Box::new(rewrite_invalid_lookup(failure, &abbreviated))),
    }
}

pub(super) fn prefix_message(text: &str, enable_jwt_auth: bool) -> String {
    let masked = mask(text);
    let hint = if !enable_jwt_auth && is_jwt(Some(text)) {
        JWT_AUTH_DISABLED_HINT
    } else {
        ""
    };
    format!(
        "betterlite Virtual Key expected. Received={masked}, expected to start with 'sk-'.{hint}"
    )
}

// first four and last four characters of a key longer than eight, and a bare mask for anything shorter
fn mask(text: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= 8 {
        return "****".to_owned();
    }
    let first: String = characters.iter().take(4).collect();
    let last: String = characters
        .iter()
        .skip(characters.len().saturating_sub(4))
        .collect();
    format!("{first}****{last}")
}

// a 401 from the identity store keeps its status, type, param and code, and gets the native lookup text
fn rewrite_invalid_lookup(failure: AuthFailure, abbreviation: &str) -> AuthFailure {
    let AuthFailure::Proxy {
        mut exception,
        invalid_virtual_key,
    } = failure
    else {
        return failure;
    };
    if exception.code != "401" {
        return AuthFailure::Proxy {
            exception,
            invalid_virtual_key,
        };
    }
    exception.message = format!(
        "Authentication Error, Invalid proxy server token passed. Received API Key = {abbreviation}. Unable to find token in cache or `LiteLLM_VerificationTokenTable`"
    );
    AuthFailure::Proxy {
        exception,
        invalid_virtual_key,
    }
}
