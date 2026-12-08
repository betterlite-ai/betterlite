use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::records::UnregisteredClientBehavior;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_paths::paths::Document;
use serde_json::Value;

use super::claims::claim_value;
use super::pending::{ADMIN_SENTINEL, NO_MAPPING_SENTINEL, PendingAutoRegister};
use super::ports::{LookupDependencies, Resolution};
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::{
    JwtError, JwtMappingSource, get_jwt_key_mapping_object, jwt_key_mapping_cache_key,
};
use crate::auth_read::table::AuthReadError;
use crate::jwt_verification::normalize::LITELLM_JWT_ISSUER_CLAIM;

struct Policy {
    field: String,
    issuer: Option<String>,
    behavior: UnregisteredClientBehavior,
}
// whether the no-match policy answers a sentinel already in the cache or a miss this request just found
#[derive(Clone, Copy)]
enum Miss {
    Cached,
    Fresh,
}
// _resolve_jwt_to_virtual_key: the issuer-scoped claim maps to an active virtual key, or the configured policy answers.
pub async fn resolve_jwt_to_virtual_key(
    claims: &Document,
    deps: &LookupDependencies<'_>,
) -> Result<Resolution, AuthFailure> {
    let Some(policy) = policy(claims, deps.settings) else {
        return Ok(Resolution::Fallback);
    };
    let Some(value) = claim_value(claims, &policy.field)? else {
        tracing::debug!(
            "JWT Key Mapping: Claim field '{}' not found in JWT claims.",
            policy.field
        );
        return missing_claim(&policy);
    };
    // str(claim_value) for the scalars LiteLLM promises; arrays and objects take standard JSON text instead of repr
    let claim_text = match &value.json {
        Value::String(text) => text.clone(),
        Value::Bool(flag) => String::from(if *flag { "True" } else { "False" }),
        Value::Number(number) => number.to_string(),
        Value::Null | Value::Array(_) | Value::Object(_) => value.json.to_string(),
    };
    let cache_key = jwt_key_mapping_cache_key(&policy.field, &claim_text, policy.issuer.as_deref());
    let cached = deps.cache.get(&cache_key).await;
    match cached.as_deref() {
        Some(ADMIN_SENTINEL) => {
            // the sentinel only steers AUTO_REGISTER; every other policy looks the claim up again
            if policy.behavior == UnregisteredClientBehavior::AutoRegister {
                return Ok(Resolution::Fallback);
            }
            fresh(&policy, &claim_text, &cache_key, deps).await
        }
        Some(NO_MAPPING_SENTINEL) => {
            no_match(&policy, &claim_text, &cache_key, Miss::Cached, deps).await
        }
        Some(token_hash) => resolve_identity(token_hash, deps).await,
        None => fresh(&policy, &claim_text, &cache_key, deps).await,
    }
}
// get_virtual_key_claim_field: a policy with no claim field configured never maps anything.
fn policy(claims: &Document, settings: &Settings) -> Option<Policy> {
    let issuer = claims
        .json
        .get(LITELLM_JWT_ISSUER_CLAIM)
        .and_then(|value| value.as_str());
    let field = settings.claim_field(issuer)?;
    Some(Policy {
        field: field.to_owned(),
        issuer: issuer.map(str::to_owned),
        behavior: settings.client_behavior(issuer),
    })
}
// A missing claim is an unmapped client: REJECT and AUTO_REGISTER deny it, FALLBACK falls through to team auth.
fn missing_claim(policy: &Policy) -> Result<Resolution, AuthFailure> {
    if matches!(
        policy.behavior,
        UnregisteredClientBehavior::Reject | UnregisteredClientBehavior::AutoRegister
    ) {
        return Err(http_failure(
            403,
            format!(
                "JWT Key Mapping: Required claim '{}' is missing from the JWT. Access denied.",
                policy.field
            ),
        ));
    }
    Ok(Resolution::Fallback)
}
// The no-match policy: REJECT caches a fresh miss and denies, AUTO_REGISTER evicts a cached one
// and defers, FALLBACK caches a fresh miss and lets team auth run.
async fn no_match(
    policy: &Policy,
    claim_text: &str,
    cache_key: &str,
    miss: Miss,
    deps: &LookupDependencies<'_>,
) -> Result<Resolution, AuthFailure> {
    match policy.behavior {
        UnregisteredClientBehavior::Reject => {
            if matches!(miss, Miss::Fresh) {
                cache_miss(cache_key, deps).await?;
            }
            Err(no_mapping_denial(policy, claim_text))
        }
        UnregisteredClientBehavior::AutoRegister => {
            if deps.source.is_none() {
                return Err(no_database_denial());
            }
            if matches!(miss, Miss::Cached) {
                deps.cache.delete(cache_key).await?;
            }
            Ok(pending_resolution(policy, claim_text, cache_key))
        }
        UnregisteredClientBehavior::FallbackTeamMapping => {
            if matches!(miss, Miss::Fresh) {
                cache_miss(cache_key, deps).await?;
            }
            Ok(Resolution::Fallback)
        }
    }
}
// No cache entry: the issuer-scoped row wins, then the global row, and the no-match policy answers the rest.
async fn fresh(
    policy: &Policy,
    claim_text: &str,
    cache_key: &str,
    deps: &LookupDependencies<'_>,
) -> Result<Resolution, AuthFailure> {
    let Some(source) = deps.source else {
        return no_match(policy, claim_text, cache_key, Miss::Fresh, deps).await;
    };
    match lookup_jwt_mapping_token_hash(policy, claim_text, cache_key, source, deps).await? {
        Some(mapped) => resolve_identity(&mapped, deps).await,
        None => no_match(policy, claim_text, cache_key, Miss::Fresh, deps).await,
    }
}
// _lookup_jwt_mapping_token_hash: each tier caches under its own key, so a global hit never lands under an issuer.
async fn lookup_jwt_mapping_token_hash(
    policy: &Policy,
    claim_text: &str,
    cache_key: &str,
    source: &dyn JwtMappingSource,
    deps: &LookupDependencies<'_>,
) -> Result<Option<String>, AuthFailure> {
    let ttl = deps.settings.virtual_keys.virtual_key_mapping_cache_ttl;
    let scoped =
        get_jwt_key_mapping_object(&policy.field, claim_text, policy.issuer.as_deref(), source)
            .await
            .map_err(mapping_failure)?;
    if let Some(token) = scoped {
        deps.cache.set(cache_key, &token, ttl).await?;
        return Ok(Some(token));
    }
    if policy.issuer.is_none() {
        return Ok(None);
    }
    let global_key = jwt_key_mapping_cache_key(&policy.field, claim_text, None);
    let cached_global = deps.cache.get(&global_key).await;
    if let Some(token) = cached_global.filter(|value| value != NO_MAPPING_SENTINEL) {
        return Ok(Some(token));
    }
    let global = get_jwt_key_mapping_object(&policy.field, claim_text, None, source)
        .await
        .map_err(mapping_failure)?;
    if let Some(token) = &global {
        deps.cache.set(&global_key, token, ttl).await?;
    }
    Ok(global)
}
// B870 resolves and validates the mapped key; a missing or revoked key fails here rather than being bypassed.
async fn resolve_identity(
    token_hash: &str,
    deps: &LookupDependencies<'_>,
) -> Result<Resolution, AuthFailure> {
    deps.identity
        .resolve(token_hash)
        .await
        .map(|key| Resolution::Key(Box::new(key)))
}
async fn cache_miss(cache_key: &str, deps: &LookupDependencies<'_>) -> Result<(), AuthFailure> {
    deps.cache
        .set(
            cache_key,
            NO_MAPPING_SENTINEL,
            deps.settings.virtual_keys.virtual_key_mapping_cache_ttl,
        )
        .await
}
fn pending_resolution(policy: &Policy, claim_text: &str, cache_key: &str) -> Resolution {
    Resolution::Pending(Box::new(PendingAutoRegister {
        claim_field: policy.field.clone(),
        claim_value: claim_text.to_owned(),
        cache_key: cache_key.to_owned(),
        jwt_issuer: policy.issuer.clone(),
    }))
}
fn no_mapping_denial(policy: &Policy, claim_text: &str) -> AuthFailure {
    http_failure(
        403,
        format!(
            "JWT Key Mapping: No registered mapping for {}='{claim_text}'. Access denied.",
            policy.field
        ),
    )
}
fn no_database_denial() -> AuthFailure {
    http_failure(
        500,
        "JWT Key Mapping: AUTO_REGISTER requires a database connection. Configure a database or change unregistered_jwt_client_behavior.".to_owned(),
    )
}
// The caller resolves a managed agent from the JWT before mapping it; a mapped key would bypass that agent's policy.
#[must_use]
pub fn managed_agent_denial() -> AuthFailure {
    http_failure(
        403,
        "Managed agents require direct JWT authentication without virtual-key mapping".to_owned(),
    )
}
fn http_failure(status_code: u16, detail: String) -> AuthFailure {
    AuthFailure::Http {
        detail,
        param: None,
        status_code,
        invalid_virtual_key: false,
    }
}
// A database failure keeps B757's 503-when-unavailable mapping; every other read failure is an ordinary auth error.
pub fn mapping_failure(error: JwtError) -> AuthFailure {
    let database = match &error {
        JwtError::Lookup(DbLookupError::Database(source)) => Some(source),
        JwtError::Lookup(
            DbLookupError::Deadline(_) | DbLookupError::Elapsed(_) | DbLookupError::Task(_),
        ) => None,
        JwtError::Read(source) => match source.as_ref() {
            AuthReadError::Lookup(DbLookupError::Database(source)) => Some(source),
            AuthReadError::Lookup(
                DbLookupError::Deadline(_) | DbLookupError::Elapsed(_) | DbLookupError::Task(_),
            )
            | AuthReadError::Repository(_) => None,
        },
    };
    match database {
        Some(source) => AuthFailure::Database(source.clone()),
        None => AuthFailure::Other {
            message: format!("the JWT key mapping read failed: {error}"),
            param: None,
        },
    }
}
