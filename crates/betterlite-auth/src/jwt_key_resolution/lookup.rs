use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::records::UnregisteredClientBehavior;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_paths::paths::Document;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_lookup::jwt::{
    JwtError, JwtMappingSource, get_jwt_key_mapping_object, jwt_key_mapping_cache_key,
};
use crate::auth_read::table::AuthReadError;
use crate::jwt_verification::normalize::LITELLM_JWT_ISSUER_CLAIM;

use super::claims::claim_value;
use super::pending::{ADMIN_SENTINEL, NO_MAPPING_SENTINEL, PendingAutoRegister};
use super::ports::{LookupDependencies, Resolution};
use super::stringify::python_str;

const MISSING_CLAIM_STATUS: u16 = 403;
const NO_MAPPING_STATUS: u16 = 403;
const NO_DATABASE_STATUS: u16 = 500;
const MANAGED_AGENT_STATUS: u16 = 403;

struct Policy {
    field: String,
    issuer: Option<String>,
    behavior: UnregisteredClientBehavior,
}

struct MappingLookup<'query> {
    field: &'query str,
    value: &'query str,
    issuer: Option<&'query str>,
    cache_key: &'query str,
}

// _resolve_jwt_to_virtual_key: the issuer-scoped claim is mapped to an active virtual key, or the configured policy answers.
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
    let claim_text = python_str(&value);
    let cache_key = jwt_key_mapping_cache_key(&policy.field, &claim_text, policy.issuer.as_deref());
    let cached = deps.cache.get(&cache_key).await;
    let cached_text = cached.as_deref();
    if cached_text == Some(ADMIN_SENTINEL) {
        if policy.behavior == UnregisteredClientBehavior::AutoRegister {
            return Ok(Resolution::Fallback);
        }
        return fresh(&policy, &claim_text, &cache_key, deps).await;
    }
    if cached_text == Some(NO_MAPPING_SENTINEL) {
        return cached_miss(&policy, &claim_text, &cache_key, deps).await;
    }
    if let Some(token_hash) = cached_text {
        return resolve_identity(token_hash, deps).await;
    }
    fresh(&policy, &claim_text, &cache_key, deps).await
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
            MISSING_CLAIM_STATUS,
            format!(
                "JWT Key Mapping: Required claim '{}' is missing from the JWT. Access denied.",
                policy.field
            ),
        ));
    }
    Ok(Resolution::Fallback)
}

// The cache already holds this claim's miss: REJECT denies it, AUTO_REGISTER evicts and defers, FALLBACK proceeds.
async fn cached_miss(
    policy: &Policy,
    claim_text: &str,
    cache_key: &str,
    deps: &LookupDependencies<'_>,
) -> Result<Resolution, AuthFailure> {
    match policy.behavior {
        UnregisteredClientBehavior::Reject => Err(no_mapping_denial(policy, claim_text)),
        UnregisteredClientBehavior::AutoRegister => {
            if deps.source.is_none() {
                return Err(no_database_denial());
            }
            deps.cache.delete(cache_key).await?;
            Ok(pending_resolution(policy, claim_text, cache_key))
        }
        UnregisteredClientBehavior::FallbackTeamMapping => Ok(Resolution::Fallback),
    }
}

// No cache entry: the issuer-scoped row wins, then the global row, and the no-match policy answers otherwise.
async fn fresh(
    policy: &Policy,
    claim_text: &str,
    cache_key: &str,
    deps: &LookupDependencies<'_>,
) -> Result<Resolution, AuthFailure> {
    let token_hash = match deps.source {
        Some(source) => {
            let query = MappingLookup {
                field: &policy.field,
                value: claim_text,
                issuer: policy.issuer.as_deref(),
                cache_key,
            };
            lookup_jwt_mapping_token_hash(&query, source, deps).await?
        }
        None => None,
    };
    if let Some(mapped) = token_hash {
        return resolve_identity(&mapped, deps).await;
    }
    match policy.behavior {
        UnregisteredClientBehavior::Reject => {
            cache_miss(cache_key, deps).await?;
            Err(no_mapping_denial(policy, claim_text))
        }
        UnregisteredClientBehavior::AutoRegister => {
            if deps.source.is_none() {
                return Err(no_database_denial());
            }
            Ok(pending_resolution(policy, claim_text, cache_key))
        }
        UnregisteredClientBehavior::FallbackTeamMapping => {
            cache_miss(cache_key, deps).await?;
            Ok(Resolution::Fallback)
        }
    }
}

// _lookup_jwt_mapping_token_hash: each tier is cached under its own key, so a global hit never lands under an issuer.
async fn lookup_jwt_mapping_token_hash(
    query: &MappingLookup<'_>,
    source: &dyn JwtMappingSource,
    deps: &LookupDependencies<'_>,
) -> Result<Option<String>, AuthFailure> {
    let scoped = get_jwt_key_mapping_object(query.field, query.value, query.issuer, source)
        .await
        .map_err(mapping_failure)?;
    if let Some(token) = scoped {
        deps.cache
            .set(query.cache_key, &token, mapping_ttl(deps))
            .await?;
        return Ok(Some(token));
    }
    if query.issuer.is_none() {
        return Ok(None);
    }
    let global_key = jwt_key_mapping_cache_key(query.field, query.value, None);
    let cached_global = deps.cache.get(&global_key).await;
    if let Some(token) = cached_global.filter(|value| value != NO_MAPPING_SENTINEL) {
        return Ok(Some(token));
    }
    let global = get_jwt_key_mapping_object(query.field, query.value, None, source)
        .await
        .map_err(mapping_failure)?;
    if let Some(token) = &global {
        deps.cache
            .set(&global_key, token, mapping_ttl(deps))
            .await?;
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
        .set(cache_key, NO_MAPPING_SENTINEL, mapping_ttl(deps))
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

fn mapping_ttl(deps: &LookupDependencies<'_>) -> f64 {
    deps.settings.virtual_keys.virtual_key_mapping_cache_ttl
}

fn no_mapping_denial(policy: &Policy, claim_text: &str) -> AuthFailure {
    http_failure(
        NO_MAPPING_STATUS,
        format!(
            "JWT Key Mapping: No registered mapping for {}='{claim_text}'. Access denied.",
            policy.field
        ),
    )
}

fn no_database_denial() -> AuthFailure {
    http_failure(
        NO_DATABASE_STATUS,
        "JWT Key Mapping: AUTO_REGISTER requires a database connection. Configure a database or change unregistered_jwt_client_behavior.".to_owned(),
    )
}

// The caller resolves a managed agent from the JWT before mapping it; a mapped key would bypass that agent's policy.
#[must_use]
pub fn managed_agent_denial() -> AuthFailure {
    http_failure(
        MANAGED_AGENT_STATUS,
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
