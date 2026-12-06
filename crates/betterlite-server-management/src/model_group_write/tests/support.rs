use std::collections::{BTreeSet, VecDeque};
use std::future::{Future, ready};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt;
use tracing_subscriber::fmt::MakeWriter;

use crate::model_group_data::errors::{GroupDataError, HttpFailure};
use crate::model_group_data::ports::{ModelAccessGroupCache, ModelNameSource};
use crate::model_group_data::types::DeploymentRow;
use crate::model_reload::cache::ReconcileOutcome;

use super::super::failure::WriteFailure;
use super::super::ports::{GroupReload, NameCheck};
use super::super::types::{NewModelGroupRequest, UpdateModelGroupRequest};

// The one log every fake and the reload port write to, so a test can pin the order the handler performed its steps in.
#[derive(Clone, Default)]
pub(crate) struct Operations(Arc<Mutex<Vec<String>>>);

impl Operations {
    pub(crate) fn record(&self, operation: String) {
        let mut log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        log.push(operation);
    }

    pub(crate) fn list(&self) -> Vec<String> {
        let log = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        log.clone()
    }
}

// Records every eviction batch the budget row delete asks for.
pub(crate) struct RecordingCache {
    operations: Operations,
}

impl RecordingCache {
    pub(crate) fn new(operations: Operations) -> Self {
        Self { operations }
    }
}

impl ModelAccessGroupCache for RecordingCache {
    fn evict_group_cache_keys(&self, cache_keys: &[String]) -> impl Future<Output = ()> + Send {
        for key in cache_keys {
            self.operations.record(format!("evict:{key}"));
        }
        ready(())
    }
}

// The two reload calls, with the before/reload answers the case scripts and every call in the shared operation log.
pub(crate) struct ScriptedReload {
    live_before: BTreeSet<String>,
    outcome: ReconcileOutcome,
    operations: Operations,
}

impl ScriptedReload {
    pub(crate) fn new(
        operations: Operations,
        live_before: &[&str],
        still_desired: Option<&[&str]>,
        live_after: Option<&[&str]>,
    ) -> Self {
        Self {
            live_before: names_set(live_before),
            outcome: ReconcileOutcome {
                still_desired: still_desired.map(names_set),
                live_after: live_after.map(names_set),
            },
            operations,
        }
    }
}

impl GroupReload for ScriptedReload {
    fn live_model_ids(&self) -> BTreeSet<String> {
        self.operations.record("snapshot".to_owned());
        self.live_before.clone()
    }

    fn clear_cache(&self) -> impl Future<Output = ReconcileOutcome> + Send {
        self.operations.record("clear_cache".to_owned());
        ready(self.outcome.clone())
    }
}

// proxy_server.llm_router as validate_models_exist reads it: names, or no router, or a failing read.
pub(crate) struct NamesSource {
    names: Option<Vec<String>>,
    failure: Option<String>,
}

impl NamesSource {
    pub(crate) fn with_names(values: &[&str]) -> Self {
        Self {
            names: Some(names(values)),
            failure: None,
        }
    }

    pub(crate) fn failing(message: &str) -> Self {
        Self {
            names: Some(Vec::new()),
            failure: Some(message.to_owned()),
        }
    }
}

impl ModelNameSource for NamesSource {
    fn model_names(&self) -> Result<Option<Vec<String>>, GroupDataError> {
        self.failure.as_ref().map_or_else(
            || Ok(self.names.clone()),
            |message| {
                Err(GroupDataError::Runtime {
                    message: message.clone(),
                })
            },
        )
    }
}

pub(crate) fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

pub(crate) fn names_set(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

pub(crate) fn name_check(source: Option<&NamesSource>) -> NameCheck<'_> {
    NameCheck {
        source: source.map(|found: &NamesSource| -> &dyn ModelNameSource { found }),
        read_through: None,
    }
}

pub(crate) fn new_request(
    access_group: &str,
    model_names: Option<&[&str]>,
    model_ids: Option<&[&str]>,
) -> NewModelGroupRequest {
    NewModelGroupRequest {
        access_group: access_group.to_owned(),
        model_names: model_names.map(names),
        model_ids: model_ids.map(names),
    }
}

impl From<NewModelGroupRequest> for UpdateModelGroupRequest {
    fn from(request: NewModelGroupRequest) -> Self {
        Self {
            model_names: request.model_names,
            model_ids: request.model_ids,
        }
    }
}

pub(crate) fn update_request(
    model_names: Option<&[&str]>,
    model_ids: Option<&[&str]>,
) -> UpdateModelGroupRequest {
    UpdateModelGroupRequest::from(new_request("", model_names, model_ids))
}

pub(crate) fn access_groups(row: &DeploymentRow) -> Vec<String> {
    let Some(Json::Object(info)) = &row.model_info else {
        return Vec::new();
    };
    match info.get("access_groups") {
        Some(Json::List(items)) => items.iter().filter_map(text_item).collect(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    }
}

fn text_item(item: &Json) -> Option<String> {
    match item {
        Json::Text(value) => Some(value.clone()),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) | Json::List(_) => None,
    }
}

pub(crate) fn answer(failure: WriteFailure) -> HttpFailure {
    match failure {
        WriteFailure::Answer(answer) => answer,
        WriteFailure::Escaped(error) => panic!("expected a handler answer, got {error}"),
    }
}

pub(crate) fn escaped(failure: WriteFailure) -> String {
    match failure {
        WriteFailure::Escaped(error) => error.to_string(),
        WriteFailure::Answer(answer) => panic!(
            "expected an escaped error, got {} {}",
            answer.status, answer.message
        ),
    }
}

#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(crate) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).expect("the captured log lines are UTF-8")
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

pub(crate) fn capture_logs(level: Level) -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(level)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

// A queue of injected failures every fake database call pops from once.
#[derive(Default)]
pub(crate) struct Failures(Mutex<VecDeque<String>>);

impl Failures {
    pub(crate) fn push(&self, message: &str) {
        let mut queued = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        queued.push_back(message.to_owned());
    }

    pub(crate) fn pop(&self) -> Option<String> {
        let mut queued = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        queued.pop_front()
    }
}

pub(crate) fn runtime(message: String) -> GroupDataError {
    GroupDataError::Runtime { message }
}

// The JsonObject the strip and tag paths store for one group.
pub(crate) fn tagged_info(group: &str) -> JsonObject {
    JsonObject::from([(
        "access_groups".to_owned(),
        Json::List(vec![Json::Text(group.to_owned())]),
    )])
}
