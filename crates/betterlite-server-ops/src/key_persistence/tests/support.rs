use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::WritePorts;
use betterlite_db::key_user_writes::retry::{FailureEvent, FailureFuture, FailureSink, WriteClock};
use betterlite_db::migration_ledger::lock::JitterSource;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_spend::RetryPause;
use betterlite_secrets::error::SecretError;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, NonceSource, StoredCipher};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;

use betterlite_server_management::access_group_sync::fixtures::{
    ScriptedCache, ScriptedKeyDatabase,
};
use betterlite_server_management::key_policy_fields::KeyClock;

use super::super::input::{ArgsMap, GenerateKeyInput};
use super::super::settings::{KeyPersistenceSettings, KeyPersistenceState};

pub(super) type Cipher = StoredCipher<CountingNonces, TracingDiagnostics>;

pub(super) struct Fixture {
    now: DateTime<Utc>,
    reset: BudgetResetSettings,
    database: TimeZoneDatabase,
}

impl Fixture {
    pub(super) fn clock(&self) -> KeyClock<'_> {
        KeyClock {
            now: self.now,
            reset: &self.reset,
            database: &self.database,
        }
    }

    pub(super) fn state<'state>(
        &'state self,
        database: Option<&'state PostgresStore>,
        membership: &'state ScriptedKeyDatabase,
        cache: &'state ScriptedCache,
        settings: &'state KeyPersistenceSettings,
        ports: &'state Ports,
    ) -> KeyPersistenceState<'state, ScriptedKeyDatabase, ScriptedCache> {
        KeyPersistenceState {
            database,
            models: None,
            configured: None,
            membership,
            cache,
            settings,
            ports: ports.write_ports(),
            clock: self.clock(),
        }
    }
}

pub(super) fn fixture() -> Fixture {
    Fixture {
        now: instant("2026-05-01T10:00:00.123456Z"),
        reset: BudgetResetSettings::default(),
        database: TimeZoneDatabase::from_env(),
    }
}

pub(super) fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("a timestamp")
        .with_timezone(&Utc)
}

pub(super) fn settings() -> KeyPersistenceSettings {
    KeyPersistenceSettings::default()
}

// The source's argument defaults, so a test names only the fields it changes.
pub(super) fn empty_input() -> GenerateKeyInput {
    GenerateKeyInput::default()
}

pub(super) fn object(document: &str) -> BTreeMap<String, JsonData> {
    let JsonData::Object(fields) = json(document) else {
        panic!("the fixture is a JSON object");
    };
    fields
}

pub(super) fn json(document: &str) -> JsonData {
    serde_json::from_str(document).expect("a JSON document")
}

pub(super) fn text(value: &str) -> JsonData {
    JsonData::String(value.to_owned())
}

pub(super) fn strings(values: &[&str]) -> JsonData {
    JsonData::Array(values.iter().map(|value| text(value)).collect())
}

pub(super) fn map(value: JsonData) -> ArgsMap<JsonData> {
    let JsonData::Object(fields) = value else {
        panic!("the fixture is a JSON object");
    };
    ArgsMap(Some(fields))
}

#[derive(Default)]
pub(super) struct CountingNonces {
    calls: AtomicUsize,
}

impl CountingNonces {
    pub(super) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl NonceSource for CountingNonces {
    fn fill(&self, nonce: &mut [u8]) -> Result<(), SecretError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        nonce.fill(7_u8);
        Ok(())
    }
}

pub(super) struct BrokenNonces;

impl NonceSource for BrokenNonces {
    fn fill(&self, _nonce: &mut [u8]) -> Result<(), SecretError> {
        Err(SecretError::MissingKey)
    }
}

pub(super) fn cipher() -> Cipher {
    cipher_with(Some(SecretString::from("b893-signing-key")))
}

pub(super) fn failing_cipher() -> Cipher {
    cipher_with(None)
}

fn cipher_with(signing_key: Option<SecretString>) -> Cipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key,
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: CountingNonces::default(),
        diagnostics: TracingDiagnostics,
    }
}

#[derive(Default)]
pub(super) struct ConstantClock;

impl WriteClock for ConstantClock {
    fn now(&self) -> DateTime<Utc> {
        instant("2026-05-01T10:00:00.123456Z")
    }

    fn instant(&self) -> Instant {
        Instant::now()
    }
}

#[derive(Default)]
pub(super) struct ZeroJitter;

impl JitterSource for ZeroJitter {
    fn uniform_nanos(&self, _upper_exclusive_nanos: u64) -> u64 {
        0
    }
}

#[derive(Default)]
pub(super) struct ZeroPause;

impl RetryPause for ZeroPause {
    fn pause(&self, _delay: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

#[derive(Default)]
pub(super) struct QuietSink;

impl FailureSink for QuietSink {
    fn record(&self, _event: FailureEvent<'_>) -> FailureFuture<'_> {
        Box::pin(async {})
    }
}

#[derive(Default)]
pub(super) struct Ports {
    clock: ConstantClock,
    jitter: ZeroJitter,
    pause: ZeroPause,
    sink: QuietSink,
}

impl Ports {
    pub(super) fn write_ports(&self) -> WritePorts<'_> {
        WritePorts {
            clock: &self.clock,
            jitter: &self.jitter,
            pause: &self.pause,
            sink: &self.sink,
        }
    }
}
