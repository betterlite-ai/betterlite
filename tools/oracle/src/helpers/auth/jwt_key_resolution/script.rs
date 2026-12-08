use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_auth::jwt_key_resolution::ports::{
    KeyCreator, MappingCache, MappingWrite, MappingWriteError, NewKey, NewMapping,
};
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use secrecy::SecretString;

use super::case::{self, Delete, Mapping, Scenario, Write};

// The scripted cache, mapping table, identity store and key writers the case drives, recording every read and write.
pub(super) struct Script {
    rows: Mutex<Vec<Mapping>>,
    winner: Option<Mapping>,
    cache: Mutex<BTreeMap<String, String>>,
    keys: BTreeMap<String, UserAPIKeyAuth>,
    plaintext: SecretString,
    write: Write,
    delete: Delete,
    events: Mutex<Vec<String>>,
}

impl Script {
    pub(super) fn new(scenario: &Scenario) -> Result<Self, Box<HelperError>> {
        let mut keys = BTreeMap::new();
        for (hash, row) in &scenario.identity {
            let key = case::key(hash, row).or_value_error()?;
            keys.insert(hash.clone(), key);
        }
        Ok(Self {
            rows: Mutex::new(scenario.mappings.clone()),
            winner: scenario.winner.clone(),
            cache: Mutex::new(scenario.cache.clone()),
            keys,
            plaintext: SecretString::from(
                scenario
                    .plaintext
                    .clone()
                    .unwrap_or_else(|| "sk-auto-registered".to_owned()),
            ),
            write: scenario.mapping_write,
            delete: scenario.delete_key,
            events: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn events(&self) -> Vec<String> {
        lock(&self.events).clone()
    }

    fn record(&self, event: String) {
        lock(&self.events).push(event);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[async_trait]
impl MappingCache for Script {
    async fn get(&self, key: &str) -> Option<String> {
        self.record(format!("cache get {key}"));
        lock(&self.cache).get(key).cloned()
    }

    async fn set(&self, key: &str, value: &str, ttl: f64) -> Result<(), AuthFailure> {
        self.record(format!("cache set {key} {value} ttl {ttl}"));
        lock(&self.cache).insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    async fn delete(&self, key: &str) -> Result<(), AuthFailure> {
        self.record(format!("cache delete {key}"));
        lock(&self.cache).remove(key);
        Ok(())
    }
}

#[async_trait]
impl JwtMappingSource for Script {
    async fn find_active_mapping(
        &self,
        filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        self.record(format!(
            "mapping find {} {} issuer={} active={}",
            filter.claim_name, filter.claim_value, filter.issuer, filter.active
        ));
        Ok(lock(&self.rows)
            .iter()
            .find(|row| {
                case::active(row) == filter.active
                    && row.jwt_issuer == filter.issuer
                    && row.jwt_claim_name == filter.claim_name
                    && row.jwt_claim_value == filter.claim_value
            })
            .map(|row| JwtMappingRow {
                token: row.token.clone(),
                jwt_issuer: row.jwt_issuer.clone(),
                jwt_claim_name: row.jwt_claim_name.clone(),
                jwt_claim_value: row.jwt_claim_value.clone(),
            }))
    }

    async fn mappings_for_tokens(
        &self,
        _hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        Ok(Vec::new())
    }
}

#[async_trait]
impl MasterKeyResolver for Script {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        self.record(format!("identity resolve {hashed_token}"));
        match self.keys.get(hashed_token).cloned() {
            Some(key) => Ok(key),
            None => Err(AuthFailure::Other {
                message: "Invalid proxy server token passed".to_owned(),
                param: None,
            }),
        }
    }
}

#[async_trait]
impl KeyCreator for Script {
    async fn create(&self, request: NewKey<'_>) -> Result<SecretString, AuthFailure> {
        self.record(format!(
            "key create team={} user={} org={} agent={} metadata auto_registered=true jwt_claim_field={} jwt_claim_value={}",
            option(request.team_id),
            option(request.user_id),
            option(request.organization_id),
            option(request.agent_id),
            request.metadata_claim_field,
            request.metadata_claim_value
        ));
        Ok(self.plaintext.clone())
    }
}

#[async_trait]
impl MappingWrite for Script {
    async fn create(&self, mapping: NewMapping<'_>) -> Result<(), MappingWriteError> {
        self.record(format!(
            "mapping create issuer={} claim={} value={} token={} created_by={} updated_by={}",
            mapping.jwt_issuer,
            mapping.jwt_claim_name,
            mapping.jwt_claim_value,
            mapping.token,
            mapping.created_by,
            mapping.updated_by
        ));
        match self.write {
            Write::Ok => Ok(()),
            Write::Unique => {
                // the concurrent winner's row exists only after this request's blocked insert
                if let Some(winner) = &self.winner {
                    lock(&self.rows).push(winner.clone());
                }
                Err(MappingWriteError::message(
                    "Unique constraint failed on the fields: (`jwt_issuer`,`jwt_claim_name`,`jwt_claim_value`)"
                        .to_owned(),
                ))
            }
            Write::Fail => Err(MappingWriteError::message(
                "mapping write refused".to_owned(),
            )),
        }
    }

    async fn delete_key(&self, token_hash: &str) -> Result<(), MappingWriteError> {
        self.record(format!("orphan delete {token_hash}"));
        match self.delete {
            Delete::Ok => Ok(()),
            Delete::Fail => Err(MappingWriteError::message("delete refused".to_owned())),
        }
    }
}

fn option(value: Option<&str>) -> &str {
    match value {
        Some(text) => text,
        None => "none",
    }
}
