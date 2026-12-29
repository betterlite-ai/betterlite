use betterlite_auth::auth_model_lists::parameters::{CREDENTIAL_FIELDS, ModelParameters};
use betterlite_auth::auth_model_lists::wildcard::WildcardError;
use betterlite_models::decisions::Json;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::routing_baselines::digest::canonical_sha256;

mod tests;

// ModelParameters exposes text fields only, so carry the full row identity on the private listing copy.
pub(crate) const ROW_FINGERPRINT: &str = "_betterlite_listing_fingerprint";

// A listing transports only the endpoint credentials. Keep other credentials out of
// the normalizer's working copy and the copies made during wildcard expansion.
pub(crate) fn row_parameters(mut raw: JsonObject) -> Result<ModelParameters, WildcardError> {
    let mut fields = JsonObject::new();
    let mut identity = JsonObject::new();
    for name in CREDENTIAL_FIELDS {
        let Some(value) = raw
            .swap_remove(name)
            .filter(|item| !matches!(item, Json::Null))
        else {
            continue;
        };
        // The API key is hashed after credential hydration at the provider boundary.
        if name == "api_key" {
            fields.insert(name.to_owned(), value);
            continue;
        }
        let digest = protected(&value);
        let parameter = match name {
            "api_base" | "api_version" => value,
            _ => digest.clone(),
        };
        identity.insert(name.to_owned(), digest);
        fields.insert(name.to_owned(), parameter);
    }
    // Router storage omits nulls. Restore the default flags before calculating identity.
    for (name, value) in litellm_params(&raw).map_err(|_error| WildcardError::Lookup)? {
        identity.insert(name.clone(), protected(&value));
        fields.insert(name, value);
    }
    let fingerprint = canonical_sha256(&Json::Object(identity));
    fields.insert(ROW_FINGERPRINT.to_owned(), Json::Text(fingerprint));
    Ok(ModelParameters::parse(&fields)?)
}

// Credentials can be objects or lists, and provider-specific parameters may also contain secrets.
fn protected(value: &Json) -> Json {
    match value {
        Json::Text(text) => Json::Text(hash_token(text)),
        Json::List(items) => Json::List(items.iter().map(protected).collect()),
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), protected(item)))
                .collect(),
        ),
        Json::Null | Json::Bool(_) | Json::Number(_) => value.clone(),
    }
}
