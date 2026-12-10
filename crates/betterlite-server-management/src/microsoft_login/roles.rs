use betterlite_auth::jwt_claims::decode::unverified_claims;
use secrecy::{ExposeSecret as _, SecretString};

// Only the ID token returned by the configured OAuth exchange reaches this projection.
#[must_use]
pub fn app_roles_from_id_token(token: Option<&SecretString>) -> Vec<String> {
    let Some(encoded) = token.filter(|value| !value.expose_secret().is_empty()) else {
        tracing::debug!("No id_token provided for app role extraction");
        return Vec::new();
    };
    let Some(claims) = unverified_claims(encoded.expose_secret()) else {
        tracing::error!("Microsoft ID token could not be decoded for app roles");
        return Vec::new();
    };
    // Selection precedes the list check: a nonempty scalar masks a valid roles array.
    let selected = claims
        .json
        .get("app_roles")
        .filter(|value| {
            !value.is_null()
                && value.as_bool() != Some(false)
                && value.as_i64() != Some(0)
                && value.as_str() != Some("")
                && !value.as_array().is_some_and(Vec::is_empty)
                && !value
                    .as_object()
                    .is_some_and(|fields| fields.keys().next().is_none())
        })
        .or_else(|| claims.json.get("roles"));
    let Some(members) = selected.and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    members
        .iter()
        .filter_map(|member| member.as_str())
        .map(str::to_owned)
        .collect()
}
