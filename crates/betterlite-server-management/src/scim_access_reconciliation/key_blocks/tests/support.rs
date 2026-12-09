use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::TokenDecodeError;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::error::ScimKeyRowError;
use super::super::ports::{ScimKeyEviction, ScimKeyRows};

#[derive(Clone, Default)]
pub(crate) struct EventLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EventLog {
    pub(crate) fn push(&self, entry: String) {
        lock(&self.entries).push(entry);
    }

    pub(crate) fn events(&self) -> Vec<String> {
        lock(&self.entries).clone()
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn key_row(json: &str) -> LiteLLMVerificationToken {
    serde_json::from_str(json).expect("the key row decodes")
}

pub(crate) struct WriteRecord {
    pub(crate) token: String,
    pub(crate) blocked: bool,
    pub(crate) metadata: Payload,
}

#[derive(Default)]
pub(crate) struct ScriptedRows {
    pub(crate) log: EventLog,
    pub(crate) candidates: Vec<LiteLLMVerificationToken>,
    pub(crate) fail_on: Vec<String>,
    pub(crate) read_fails: bool,
    pub(crate) writes: Mutex<Vec<WriteRecord>>,
}

#[async_trait]
impl ScimKeyRows for ScriptedRows {
    async fn candidate_keys(
        &self,
        _user_id: &str,
        blocked: bool,
    ) -> Result<Vec<LiteLLMVerificationToken>, ScimKeyRowError> {
        if self.read_fails {
            return Err(ScimKeyRowError::Decode(TokenDecodeError::NotAnObject));
        }
        self.log.push(format!("read:{blocked}"));
        Ok(self.candidates.clone())
    }

    async fn write_block(
        &self,
        token: &SecretString,
        blocked: bool,
        metadata: &Payload,
    ) -> Result<(), ScimKeyRowError> {
        let exposed = token.expose_secret().to_owned();
        self.log.push(format!("write:{exposed}"));
        if self.fail_on.contains(&exposed) {
            return Err(ScimKeyRowError::Decode(TokenDecodeError::NotAnObject));
        }
        lock(&self.writes).push(WriteRecord {
            token: exposed,
            blocked,
            metadata: metadata.clone(),
        });
        Ok(())
    }
}

pub(crate) struct RecordingEviction {
    pub(crate) log: EventLog,
}

#[async_trait]
impl ScimKeyEviction for RecordingEviction {
    async fn evict_key_object(&self, hashed_token: &SecretString) {
        self.log
            .push(format!("evict:{}", hashed_token.expose_secret()));
    }
}
