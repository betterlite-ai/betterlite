use std::collections::{BTreeMap, VecDeque};
use std::fmt::Debug;
use std::future::{Future, ready};
use std::io::{Cursor, Write as _};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_auth::identity_store::principal::principal_from_key;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_context::dynamic_logging_cache::Clock;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use betterlite_openai::openai_base_config::Object;
use serde_json::Value;
use tokio::fs;
use tracing::field::{Field, Visit};
use tracing::subscriber::{DefaultGuard, set_default};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};
use tracing_subscriber::registry;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::api::skills::hook::SkillsInjectionHook;
use crate::api::skills::hook::execution::SkillFiles;
use crate::api::skills::hook::settings::{
    DEFAULT_MAX_ITERATIONS, DEFAULT_SANDBOX_TIMEOUT, HookSettings,
};
use crate::api::skills::wiring::lookup::{SkillLookup, SkillRow, skill_projection};
use crate::skills::sandbox::session::{
    RunResult, SandboxSession, SdkFailure, SessionError, SessionOpener, SessionOptions,
};
use crate::skills::store::repository::{SkillRepository, SkillWrite};
use crate::skills::store::{HostedSkillStore, SkillIdSource, SkillPage};

pub(super) fn object(text: &str) -> Object {
    serde_json::from_str(text).unwrap()
}

pub(super) fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

pub(super) const fn hook() -> SkillsInjectionHook<(), ()> {
    SkillsInjectionHook {
        prompt_handler: (),
        executor: (),
        settings: HookSettings {
            max_iterations: DEFAULT_MAX_ITERATIONS,
            sandbox_timeout: DEFAULT_SANDBOX_TIMEOUT,
        },
    }
}

pub(super) fn caller(user_id: &str) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn anonymous() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

// a credential whose stored token is the key's hash and that carries no user, team or org
pub(super) fn key_only(api_key: &str) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert("api_key".to_owned(), JsonData::String(api_key.to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn subject_of(auth: &UserAPIKeyAuth) -> String {
    principal_from_key(auth, skill_projection(auth)).subject
}

pub(super) fn row(skill_id: &str, instructions: Option<&str>, archive: Option<&[u8]>) -> SkillRow {
    SkillRow {
        skill_id: skill_id.to_owned(),
        display_title: Some("Demo Skill".to_owned()),
        description: None,
        instructions: instructions.map(str::to_owned),
        source: "custom".to_owned(),
        latest_version: None,
        file_content: archive.map(|bytes| STANDARD.encode(bytes)),
        file_name: None,
        file_type: None,
        metadata: None,
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
    }
}

pub(super) fn archived(members: &[(&str, &[u8])]) -> Vec<u8> {
    let mut output = Cursor::new(Vec::new());
    let mut writer = ZipWriter::new(&mut output);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (name, data) in members {
        writer.start_file(*name, options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
    output.into_inner()
}

pub(super) fn files(entries: &[(&str, &str)]) -> SkillFiles {
    entries
        .iter()
        .map(|(path, content)| ((*path).to_owned(), content.as_bytes().to_vec()))
        .collect()
}

#[derive(Debug, Clone)]
pub(super) enum LookupReply {
    Found(Box<SkillRow>),
    Missing,
    Failed(&'static str),
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(super) struct LookupFailure {
    pub(super) message: &'static str,
}

pub(super) struct ScriptedLookup {
    replies: Mutex<BTreeMap<String, LookupReply>>,
    calls: Mutex<Vec<(String, String)>>,
}

impl ScriptedLookup {
    pub(super) fn new(entries: Vec<(&str, LookupReply)>) -> Self {
        Self {
            replies: Mutex::new(
                entries
                    .into_iter()
                    .map(|(skill_id, reply)| (skill_id.to_owned(), reply))
                    .collect(),
            ),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn ids(&self) -> Vec<String> {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.iter().map(|(skill_id, _)| skill_id.clone()).collect()
    }

    pub(super) fn subjects(&self) -> Vec<String> {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        calls.iter().map(|(_, subject)| subject.clone()).collect()
    }
}

impl SkillLookup for ScriptedLookup {
    type Error = LookupFailure;

    fn fetch_skill(
        &self,
        skill_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<SkillRow>, LookupFailure>> + Send {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((skill_id.to_owned(), subject_of(principal)));
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(skill_id)
            .cloned();
        let outcome = match reply {
            Some(LookupReply::Found(row)) => Ok(Some(*row)),
            Some(LookupReply::Failed(message)) => Err(LookupFailure { message }),
            Some(LookupReply::Missing) | None => Ok(None),
        };
        ready(outcome)
    }
}

pub(super) struct ScriptedRepository {
    rows: BTreeMap<String, SkillRow>,
}

impl ScriptedRepository {
    pub(super) fn with_rows(rows: Vec<SkillRow>) -> Self {
        Self {
            rows: rows
                .into_iter()
                .map(|row| (row.skill_id.clone(), row))
                .collect(),
        }
    }
}

impl SkillRepository for ScriptedRepository {
    fn availability(&self) -> Result<(), TableError> {
        Ok(())
    }

    fn create(
        &self,
        _write: SkillWrite,
    ) -> impl Future<Output = Result<SkillTable, TableError>> + Send {
        ready(Err(TableError::Publish {
            message: "the wiring tests never create a row".to_owned(),
        }))
    }

    fn find_unique(
        &self,
        skill_id: &str,
    ) -> impl Future<Output = Result<Option<SkillTable>, TableError>> + Send {
        ready(Ok(self.rows.get(skill_id).cloned()))
    }

    fn find_many(
        &self,
        _page: SkillPage,
        _created_by: Option<Vec<String>>,
    ) -> impl Future<Output = Result<Vec<SkillTable>, TableError>> + Send {
        ready(Ok(Vec::new()))
    }

    fn delete(&self, _skill_id: &str) -> impl Future<Output = Result<(), TableError>> + Send {
        ready(Ok(()))
    }
}

pub(super) fn hosted_store(rows: Vec<SkillRow>) -> HostedSkillStore<ScriptedRepository> {
    let ids: SkillIdSource = Arc::new(|| "00000000-0000-4000-8000-000000000000".to_owned());
    let clock: Clock = Arc::new(|| 1_000.0_f64);
    HostedSkillStore::new(ScriptedRepository::with_rows(rows), ids, clock).unwrap()
}

pub(super) struct ScriptedSession {
    runs: Arc<Mutex<VecDeque<RunResult>>>,
    pub(super) copies: Arc<Mutex<Vec<(String, String)>>>,
}

#[async_trait::async_trait]
impl SandboxSession for ScriptedSession {
    async fn copy_to_runtime(&self, local: &Path, sandbox_path: &str) -> Result<(), SessionError> {
        self.copies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((local.display().to_string(), sandbox_path.to_owned()));
        Ok(())
    }

    async fn copy_from_runtime(
        &self,
        source: &str,
        destination: &Path,
    ) -> Result<(), SessionError> {
        let bytes = format!("bytes of {source}");
        fs::write(destination, bytes.as_bytes())
            .await
            .map_err(|error| SessionError::Call {
                operation: "copy_from_runtime",
                source: SdkFailure {
                    message: error.to_string(),
                },
            })
    }

    async fn run(&self, _code: &str) -> Result<RunResult, SessionError> {
        let result = self
            .runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .expect("the test scripted a result for every sandbox run");
        Ok(result)
    }

    async fn close(&self) -> Result<(), SessionError> {
        Ok(())
    }
}

pub(super) struct ScriptedOpener {
    pub(super) runs: Arc<Mutex<VecDeque<RunResult>>>,
    pub(super) copies: Arc<Mutex<Vec<(String, String)>>>,
}

impl ScriptedOpener {
    pub(super) fn new(runs: Vec<RunResult>) -> Self {
        Self {
            runs: Arc::new(Mutex::new(VecDeque::from(runs))),
            copies: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

#[async_trait::async_trait]
impl SessionOpener for ScriptedOpener {
    async fn open(
        &self,
        _options: &SessionOptions,
    ) -> Result<Box<dyn SandboxSession>, SessionError> {
        Ok(Box::new(ScriptedSession {
            runs: Arc::clone(&self.runs),
            copies: Arc::clone(&self.copies),
        }))
    }
}

#[derive(Clone, Default)]
pub(super) struct CapturedLogs(Arc<Mutex<Vec<(Level, String)>>>);

impl CapturedLogs {
    pub(super) fn entries(&self) -> Vec<(Level, String)> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn warnings(&self) -> Vec<String> {
        self.entries()
            .into_iter()
            .filter(|(level, _)| *level == Level::WARN)
            .map(|(_, message)| message)
            .collect()
    }

    pub(super) fn debugs(&self) -> Vec<String> {
        self.entries()
            .into_iter()
            .filter(|(level, _)| *level == Level::DEBUG)
            .map(|(_, message)| message)
            .collect()
    }
}

#[derive(Default)]
struct CapturedField(String);

impl Visit for CapturedField {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<Inner: Subscriber> Layer<Inner> for CapturedLogs {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, Inner>) {
        let mut field = CapturedField::default();
        event.record(&mut field);
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((*event.metadata().level(), field.0));
    }
}

pub(super) fn capture() -> (CapturedLogs, DefaultGuard) {
    let logs = CapturedLogs::default();
    let guard = set_default(registry().with(logs.clone()));
    (logs, guard)
}
