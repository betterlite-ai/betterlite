#![cfg(test)]

use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::KeyIdentity;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::search_tools::convert::isoformat;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_rag::bedrock_ingestion::client::clock::Clock;
use chrono::{DateTime, NaiveDateTime, Utc};
use rstest::rstest;
use serde_json::Number;
use tracing::Level;
use tracing::subscriber::DefaultGuard;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::api::vector_management_write::error::ManagementWriteError;

use super::entry::{IngestedFile, UploadedFileInfo, build_file_metadata_entry};
use super::rows::{
    NewVectorStoreRow, RowError, StoredMetadata, StoredVectorStore, VectorStoreRows,
};
use super::store::{RagIngestStore, SaveCall};

const NOW: &str = "2026-01-02 03:04:05";
const NOW_WITH_MICROS: &str = "2026-01-02 03:04:05.000005";
const DOC_URL: &str = "https://example.test/doc.pdf";
const OTHER_URL: &str = "https://example.test/other.pdf";
const EMPTY_OPTIONS: &str = r#"{"vector_store": {}}"#;
const CUSTOM_OPTIONS: &str = r#"{
    "vector_store": {
        "custom_llm_provider": "bedrock",
        "vector_store_id": "vs-request",
        "aws_region_name": "us-east-1",
        "embedding_model": "amazon.titan-embed-text-v2:0",
        "api_key": "sk-raw-secret",
        "ttl_days": 7,
        "max_parallel_requests": 0,
        "use_in_pass_through": false,
        "empty_text": "",
        "wait_for_ingestion": null
    },
    "litellm_vector_store_params": {
        "vector_store_name": "Support Docs",
        "vector_store_description": "Team library"
    }
}"#;
const FALLBACK_OPTIONS: &str = r#"{
    "vector_store": {"custom_llm_provider": "", "vector_store_id": "vs_\u00e9\u00e9\u00e9\u00e9\u00e9\u00e9"},
    "litellm_vector_store_params": {"vector_store_name": "", "vector_store_description": ""}
}"#;

fn instant(text: &str) -> DateTime<Utc> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S")
        .expect("the fixed instant")
        .and_utc()
}

fn instant_with_fraction(text: &str) -> DateTime<Utc> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f")
        .expect("the fixed instant")
        .and_utc()
}

struct FixedClock(DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> SystemTime {
        SystemTime::from(self.0)
    }
}

// ---------------------------------------------------------------- the database port's fake

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    Find(String),
    Create(Box<NewVectorStoreRow>),
    Replace(String, String),
}

struct Failures {
    find: Option<RowError>,
    create: Option<RowError>,
    replace: Option<RowError>,
}

#[derive(Clone, Copy)]
enum Stage {
    Find,
    Create,
    Replace,
}

struct FakeRows {
    stored: Mutex<Option<StoredVectorStore>>,
    failures: Mutex<Failures>,
    calls: Mutex<Vec<Call>>,
}

impl FakeRows {
    fn new(stored: Option<StoredVectorStore>) -> Self {
        Self {
            stored: Mutex::new(stored),
            failures: Mutex::new(Failures {
                find: None,
                create: None,
                replace: None,
            }),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn with_failure(stage: Stage, error: RowError) -> Self {
        let failures = match stage {
            Stage::Find => Failures {
                find: Some(error),
                create: None,
                replace: None,
            },
            Stage::Create => Failures {
                find: None,
                create: Some(error),
                replace: None,
            },
            Stage::Replace => Failures {
                find: None,
                create: None,
                replace: Some(error),
            },
        };
        Self {
            stored: Mutex::new(None),
            failures: Mutex::new(failures),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl VectorStoreRows for FakeRows {
    async fn find(&self, vector_store_id: &str) -> Result<Option<StoredVectorStore>, RowError> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Find(vector_store_id.to_owned()));
        let failure = self.failures.lock().unwrap().find.take();
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(self.stored.lock().unwrap().clone())
    }

    async fn create(&self, row: NewVectorStoreRow) -> Result<(), RowError> {
        self.calls.lock().unwrap().push(Call::Create(Box::new(row)));
        self.failures
            .lock()
            .unwrap()
            .create
            .take()
            .map_or_else(|| Ok(()), Err)
    }

    async fn replace_metadata(
        &self,
        vector_store_id: &str,
        metadata_json: String,
    ) -> Result<(), RowError> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Replace(vector_store_id.to_owned(), metadata_json));
        self.failures
            .lock()
            .unwrap()
            .replace
            .take()
            .map_or_else(|| Ok(()), Err)
    }
}

// ---------------------------------------------------------------- the save's inputs

fn ingest_store(rows: &Arc<FakeRows>, now: DateTime<Utc>) -> RagIngestStore {
    let fake_rows = Arc::clone(rows);
    let row_store: Arc<dyn VectorStoreRows> = fake_rows;
    RagIngestStore {
        rows: row_store,
        clock: Arc::new(FixedClock(now)),
    }
}

fn key_identity() -> KeyIdentity {
    KeyIdentity {
        key_name: None,
        user_id: Some("user_a".to_owned()),
        team_id: Some("team_a".to_owned()),
        team_alias: None,
        user_role: None,
        is_session_token: false,
        blocked: false,
    }
}

fn ingest_options(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the options are a JSON object")
}

fn uploaded(filename: &str, size: u64, content_type: &str) -> UploadedFileInfo {
    UploadedFileInfo {
        filename: filename.to_owned(),
        size,
        content_type: content_type.to_owned(),
    }
}

fn connection_failure() -> RowError {
    RowError::Table(TableError::Publish {
        message: "connection refused".to_owned(),
    })
}

fn duplicate_failure() -> RowError {
    RowError::Management(ManagementWriteError::AlreadyExists {
        vector_store_id: "vs-1".to_owned(),
    })
}

async fn saved_calls(
    rows: &Arc<FakeRows>,
    ingested: &IngestedFile,
    options: &JsonObject,
    file: Option<&UploadedFileInfo>,
    file_url: Option<&str>,
) -> Vec<Call> {
    let store = ingest_store(rows, instant(NOW));
    let identity = key_identity();
    store
        .save(SaveCall {
            ingested,
            options,
            auth: &identity,
            file,
            file_url,
            store_is_managed: false,
        })
        .await;
    rows.calls()
}

// the log lines a test asserted, on one subscriber of this test's own thread
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    fn capture() -> (Self, DefaultGuard) {
        let logs = Self::default();
        let guard = tracing_subscriber::fmt()
            .with_max_level(Level::INFO)
            .with_writer(logs.clone())
            .with_ansi(false)
            .set_default();
        (logs, guard)
    }

    fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .expect("the captured log output is UTF-8")
    }
}

impl io::Write for Logs {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut logged = self
            .0
            .lock()
            .map_err(|_poisoned| io::Error::other("log buffer poisoned"))?;
        logged.extend_from_slice(buf);
        drop(logged);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Logs {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// ---------------------------------------------------------------- the entry (endpoints.py:205-254)

#[test]
fn file_entry_for_upload() {
    let upload = uploaded("a.pdf", 12, "application/pdf");
    let entry = build_file_metadata_entry(
        Some("f1"),
        Some(&upload),
        None,
        instant_with_fraction(NOW_WITH_MICROS),
    );
    assert_eq!(entry.file_id.as_deref(), Some("f1"));
    assert_eq!(entry.filename.as_deref(), Some("a.pdf"));
    assert_eq!(entry.file_url, None);
    assert_eq!(entry.ingested_at, "2026-01-02T03:04:05.000005+00:00");
    assert_eq!(entry.file_size, Some(12));
    assert_eq!(entry.content_type.as_deref(), Some("application/pdf"));
    let Json::Object(fields) = entry.into_json() else {
        panic!("an entry is a JSON object");
    };
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "file_id",
            "filename",
            "file_url",
            "ingested_at",
            "file_size",
            "content_type"
        ]
    );
    assert_eq!(fields["file_id"], Json::Text("f1".to_owned()));
    assert_eq!(fields["file_url"], Json::Null);
    assert_eq!(fields["file_size"], Json::Number(Number::from(12_u64)));
    assert_eq!(
        fields["content_type"],
        Json::Text("application/pdf".to_owned())
    );
}

#[test]
fn file_entry_for_url() {
    let entry = build_file_metadata_entry(Some("file-abc"), None, Some(DOC_URL), instant(NOW));
    assert_eq!(entry.file_id.as_deref(), Some("file-abc"));
    assert_eq!(entry.filename, None);
    assert_eq!(entry.file_url.as_deref(), Some(DOC_URL));
    assert_eq!(entry.file_size, None);
    assert_eq!(entry.content_type, None);
    let Json::Object(fields) = entry.into_json() else {
        panic!("an entry is a JSON object");
    };
    assert_eq!(
        fields.keys().map(String::as_str).collect::<Vec<_>>(),
        ["file_id", "filename", "file_url", "ingested_at"]
    );
    assert_eq!(fields["filename"], Json::Null);
    // a response without a string file_id gives file_id null
    let without_id = build_file_metadata_entry(None, None, Some(DOC_URL), instant(NOW));
    let Json::Object(without_id_fields) = without_id.into_json() else {
        panic!("an entry is a JSON object");
    };
    assert_eq!(without_id_fields.get("file_id"), Some(&Json::Null));
}

#[test]
fn file_entry_from_file_and_url_keeps_both() {
    let upload = uploaded("", 0, "");
    let entry = build_file_metadata_entry(Some("f1"), Some(&upload), Some(DOC_URL), instant(NOW));
    // an empty filename and content type are still written, and the size is written even when it is 0
    assert_eq!(entry.filename.as_deref(), Some(""));
    assert_eq!(entry.content_type.as_deref(), Some(""));
    assert_eq!(entry.file_size, Some(0));
    assert_eq!(entry.file_url.as_deref(), Some(DOC_URL));
}

#[rstest]
#[case(NOW, "2026-01-02T03:04:05+00:00")]
#[case(NOW_WITH_MICROS, "2026-01-02T03:04:05.000005+00:00")]
#[case("2026-01-02 03:04:05.123456", "2026-01-02T03:04:05.123456+00:00")]
#[case("2026-01-02 03:04:05.000100", "2026-01-02T03:04:05.000100+00:00")]
#[case("2026-01-02 03:04:05.120000", "2026-01-02T03:04:05.120000+00:00")]
fn isoformat_matches_python(#[case] given: &str, #[case] expected: &str) {
    assert_eq!(isoformat(instant_with_fraction(given)), expected);
    assert!(expected.ends_with("+00:00"));
}

// ---------------------------------------------------------------- skip_without_store_id

#[tokio::test]
async fn skip_without_store_id() {
    let (logs, _guard) = Logs::capture();
    let rows = Arc::new(FakeRows::new(None));
    let ingested = IngestedFile {
        file_id: Some("f1".to_owned()),
        vector_store_id: None,
    };
    let options = ingest_options(r#"{"vector_store": {"custom_llm_provider": "openai"}}"#);
    let calls = saved_calls(&rows, &ingested, &options, None, None).await;
    assert!(calls.is_empty());
    assert!(
        logs.text()
            .contains("Vector store ID is None or not a string, skipping database save")
    );
}

// ---------------------------------------------------------------- the create branch

fn expected_entry(file_id: &str, upload: &UploadedFileInfo, file_url: Option<&str>) -> Json {
    build_file_metadata_entry(Some(file_id), Some(upload), file_url, instant(NOW)).into_json()
}

fn assert_new_row(row: &NewVectorStoreRow, upload: &UploadedFileInfo) {
    assert_eq!(row.vector_store_id, "vs-created");
    assert_eq!(row.custom_llm_provider, "openai");
    // the first 8 characters of the response's id, not the request's or the id's bytes
    assert_eq!(row.vector_store_name, "RAG Vector Store - vs-creat");
    assert_eq!(
        row.vector_store_description,
        "Created via RAG ingest endpoint"
    );
    assert_eq!(row.team_id.as_deref(), Some("team_a"));
    assert_eq!(row.user_id.as_deref(), Some("user_a"));
    assert_eq!(row.litellm_params, None);
    let mut metadata = JsonObject::new();
    metadata.insert(
        "ingested_files".to_owned(),
        Json::List(vec![expected_entry("f1", upload, None)]),
    );
    assert_eq!(row.vector_store_metadata, metadata);
}

#[tokio::test]
async fn create_new_store() {
    let (logs, _guard) = Logs::capture();
    let rows = Arc::new(FakeRows::new(None));
    let ingested = IngestedFile {
        file_id: Some("f1".to_owned()),
        vector_store_id: Some("vs-created".to_owned()),
    };
    let options = ingest_options(
        r#"{"vector_store": {"custom_llm_provider": "openai", "vector_store_id": "vs-request"}}"#,
    );
    let upload = uploaded("a.pdf", 12, "application/pdf");
    let calls = saved_calls(&rows, &ingested, &options, Some(&upload), None).await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], Call::Find("vs-created".to_owned()));
    let Call::Create(row) = &calls[1] else {
        panic!("a missing row is created");
    };
    assert_new_row(row, &upload);
    // a record without a provider still saves the openai default
    let without_provider = ingest_options(r#"{"vector_store": {"vector_store_id": "vs-request"}}"#);
    let second_calls = saved_calls(&rows, &ingested, &without_provider, Some(&upload), None).await;
    let Call::Create(second_row) = &second_calls[3] else {
        panic!("a missing row is created");
    };
    assert_new_row(second_row, &upload);
    assert!(
        logs.text()
            .contains("Saving newly created vector store vs-created to database")
    );
    assert!(
        logs.text()
            .contains("Vector store vs-created saved to database successfully")
    );
}

fn assert_custom_row(row: &NewVectorStoreRow) {
    assert_eq!(row.custom_llm_provider, "bedrock");
    assert_eq!(row.vector_store_name, "Support Docs");
    assert_eq!(row.vector_store_description, "Team library");
    let params = row
        .litellm_params
        .clone()
        .expect("the extra fields are saved");
    assert_eq!(
        params.get("api_key"),
        Some(&Json::Text("sk-raw-secret".to_owned()))
    );
    assert_eq!(
        params.get("aws_region_name"),
        Some(&Json::Text("us-east-1".to_owned()))
    );
    assert_eq!(
        params.get("embedding_model"),
        Some(&Json::Text("amazon.titan-embed-text-v2:0".to_owned()))
    );
    assert_eq!(
        params.get("ttl_days"),
        Some(&Json::Number(Number::from(7_u64)))
    );
    // only null is dropped: false, 0 and the empty string stay
    assert_eq!(
        params.get("max_parallel_requests"),
        Some(&Json::Number(Number::from(0_u64)))
    );
    assert_eq!(params.get("use_in_pass_through"), Some(&Json::Bool(false)));
    assert_eq!(params.get("empty_text"), Some(&Json::Text(String::new())));
    assert!(!params.contains_key("custom_llm_provider"));
    assert!(!params.contains_key("vector_store_id"));
    assert!(!params.contains_key("wait_for_ingestion"));
}

fn assert_default_row(row: &NewVectorStoreRow) {
    assert_eq!(row.custom_llm_provider, "openai");
    assert_eq!(
        row.vector_store_name,
        "RAG Vector Store - vs_\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}"
    );
    assert_eq!(
        row.vector_store_description,
        "Created via RAG ingest endpoint"
    );
    assert_eq!(row.litellm_params, None);
}

#[tokio::test]
async fn create_uses_custom_names() {
    let rows = Arc::new(FakeRows::new(None));
    let first = IngestedFile {
        file_id: Some("f1".to_owned()),
        vector_store_id: Some("vs-created".to_owned()),
    };
    let custom = ingest_options(CUSTOM_OPTIONS);
    let calls = saved_calls(&rows, &first, &custom, None, Some(DOC_URL)).await;
    let Call::Create(row) = &calls[1] else {
        panic!("the first save creates a row");
    };
    assert_custom_row(row);
    // an empty custom name, description and provider fall back to the defaults, and a multibyte id is cut by character
    let second = IngestedFile {
        file_id: None,
        vector_store_id: Some("vs_\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}".to_owned()),
    };
    let empty = ingest_options(FALLBACK_OPTIONS);
    let second_calls = saved_calls(&rows, &second, &empty, None, Some(OTHER_URL)).await;
    let Call::Create(second_row) = &second_calls[3] else {
        panic!("the second save creates a row");
    };
    assert_default_row(second_row);
}

#[tokio::test]
async fn wrong_typed_options_fall_back_to_defaults() {
    let rows = Arc::new(FakeRows::new(None));
    let ingested = IngestedFile {
        file_id: None,
        vector_store_id: Some("vs_\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}".to_owned()),
    };
    let record = ingest_options(
        r#"{"vector_store": "not a record", "litellm_vector_store_params": {"vector_store_name": 7}}"#,
    );
    let calls = saved_calls(&rows, &ingested, &record, None, None).await;
    let Call::Create(row) = &calls[1] else {
        panic!("a missing row is created");
    };
    assert_default_row(row);
    let non_string = ingest_options(
        r#"{"vector_store": {"custom_llm_provider": 7}, "litellm_vector_store_params": "nope"}"#,
    );
    let second_calls = saved_calls(&rows, &ingested, &non_string, None, None).await;
    let Call::Create(second_row) = &second_calls[3] else {
        panic!("the second save creates a row");
    };
    assert_default_row(second_row);
}

// ---------------------------------------------------------------- skip_config_registered_store

#[tokio::test]
async fn skip_config_registered_store() {
    let (logs, _guard) = Logs::capture();
    let rows = Arc::new(FakeRows::new(None));
    let store = ingest_store(&rows, instant(NOW));
    let ingested = IngestedFile {
        file_id: None,
        vector_store_id: Some("vs-managed".to_owned()),
    };
    let options = ingest_options(EMPTY_OPTIONS);
    let identity = key_identity();
    store
        .save(SaveCall {
            ingested: &ingested,
            options: &options,
            auth: &identity,
            file: None,
            file_url: None,
            store_is_managed: true,
        })
        .await;
    assert_eq!(rows.calls(), vec![Call::Find("vs-managed".to_owned())]);
    assert!(
        logs.text()
            .contains("Vector store vs-managed is config-registered, skipping database save")
    );
}

// ---------------------------------------------------------------- the append branch

fn stored_row(kind: &str) -> StoredVectorStore {
    let metadata = match kind {
        "text" => Some(StoredMetadata::Text(
            r#"{"env": "prod", "ingested_files": [{"file_id": "f0"}, {"file_id": "f1"}]}"#
                .to_owned(),
        )),
        "object" => Some(StoredMetadata::Object(ingest_options(
            r#"{"ingested_files": [{"file_id": "f0"}]}"#,
        ))),
        "none" => None,
        "empty_text" => Some(StoredMetadata::Text(String::new())),
        "empty_object" => Some(StoredMetadata::Object(JsonObject::new())),
        "not_a_list" => Some(StoredMetadata::Text(
            r#"{"ingested_files": "nope"}"#.to_owned(),
        )),
        "null_files" => Some(StoredMetadata::Text(
            r#"{"ingested_files": null}"#.to_owned(),
        )),
        other => panic!("unknown stored metadata shape {other}"),
    };
    StoredVectorStore {
        vector_store_metadata: metadata,
    }
}

fn assert_appended(calls: &[Call], upload: &UploadedFileInfo, expected: usize, keeps_env: bool) {
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], Call::Find("vs-1".to_owned()));
    let Call::Replace(vector_store_id, metadata_json) = &calls[1] else {
        panic!("an existing row has its metadata replaced");
    };
    assert_eq!(vector_store_id, "vs-1");
    let metadata = serde_json::from_str::<JsonObject>(metadata_json).unwrap();
    let Some(Json::List(files)) = metadata.get("ingested_files") else {
        panic!("ingested_files is an array");
    };
    assert_eq!(files.len(), expected);
    assert_eq!(files.last(), Some(&expected_entry("f9", upload, None)));
    // safe_dumps sorts the object keys, unlike LiteLLM's json.dumps
    let Some(Json::Object(entry)) = files.last() else {
        panic!("the appended entry is a JSON object");
    };
    assert_eq!(
        entry.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "content_type",
            "file_id",
            "file_size",
            "file_url",
            "filename",
            "ingested_at"
        ]
    );
    assert_eq!(metadata.contains_key("env"), keeps_env);
}

#[rstest]
// a stored JSON text keeps its other keys and gets the new entry after the two it had
#[case("text", false, 3)]
#[case("object", false, 2)]
#[case("none", false, 1)]
#[case("empty_text", false, 1)]
#[case("empty_object", false, 1)]
#[case("not_a_list", false, 1)]
#[case("null_files", false, 1)]
// a managed store with a row already saved still gets the file appended
#[case("text", true, 3)]
#[tokio::test]
async fn append_to_existing_store(
    #[case] kind: &str,
    #[case] managed: bool,
    #[case] expected: usize,
) {
    let (logs, _guard) = Logs::capture();
    let rows = Arc::new(FakeRows::new(Some(stored_row(kind))));
    let store = ingest_store(&rows, instant(NOW));
    let ingested = IngestedFile {
        file_id: Some("f9".to_owned()),
        vector_store_id: Some("vs-1".to_owned()),
    };
    let options = ingest_options(EMPTY_OPTIONS);
    let identity = key_identity();
    let upload = uploaded("new.pdf", 3, "application/pdf");
    store
        .save(SaveCall {
            ingested: &ingested,
            options: &options,
            auth: &identity,
            file: Some(&upload),
            file_url: None,
            store_is_managed: managed,
        })
        .await;
    assert_appended(&rows.calls(), &upload, expected, kind == "text");
    assert!(
        logs.text()
            .contains("Vector store vs-1 already exists, appending file to metadata")
    );
    assert!(
        logs.text()
            .contains("Added file new.pdf to vector store vs-1 metadata")
    );
}

#[tokio::test]
async fn append_labels_a_url_entry_when_the_filename_is_empty() {
    let (logs, _guard) = Logs::capture();
    let rows = Arc::new(FakeRows::new(Some(stored_row("empty_object"))));
    let ingested = IngestedFile {
        file_id: None,
        vector_store_id: Some("vs-1".to_owned()),
    };
    let options = ingest_options(EMPTY_OPTIONS);
    let upload = uploaded("", 0, "");
    saved_calls(&rows, &ingested, &options, Some(&upload), Some(DOC_URL)).await;
    assert!(
        logs.text()
            .contains("Added file https://example.test/doc.pdf to vector store vs-1 metadata")
    );
}

#[tokio::test]
async fn append_labels_an_entry_with_an_empty_url_as_unknown() {
    let (logs, _guard) = Logs::capture();
    let rows = Arc::new(FakeRows::new(Some(stored_row("empty_object"))));
    let ingested = IngestedFile {
        file_id: None,
        vector_store_id: Some("vs-1".to_owned()),
    };
    let options = ingest_options(EMPTY_OPTIONS);
    saved_calls(&rows, &ingested, &options, None, Some("")).await;
    assert!(
        logs.text()
            .contains("Added file Unknown to vector store vs-1 metadata")
    );
}

// ---------------------------------------------------------------- database_errors_are_swallowed

fn failing_rows(stage: &str) -> Arc<FakeRows> {
    match stage {
        "find" => Arc::new(FakeRows::with_failure(Stage::Find, connection_failure())),
        "create" => Arc::new(FakeRows::with_failure(Stage::Create, connection_failure())),
        "duplicate" => Arc::new(FakeRows::with_failure(Stage::Create, duplicate_failure())),
        "replace" => {
            let rows = Arc::new(FakeRows::with_failure(Stage::Replace, connection_failure()));
            *rows.stored.lock().unwrap() = Some(stored_row("object"));
            rows
        }
        "stored" => Arc::new(FakeRows::new(Some(StoredVectorStore {
            vector_store_metadata: Some(StoredMetadata::Text("not json at all".to_owned())),
        }))),
        other => panic!("unknown failing stage {other}"),
    }
}

#[rstest]
#[case("find", "config sync publication failed: connection refused", 1)]
#[case("create", "config sync publication failed: connection refused", 2)]
#[case("replace", "config sync publication failed: connection refused", 2)]
#[case("stored", "the stored vector store metadata is not a JSON object", 1)]
#[case("duplicate", "Vector store with ID vs-1 already exists", 2)]
#[tokio::test]
async fn database_errors_are_swallowed(
    #[case] stage: &str,
    #[case] message: &str,
    #[case] calls_expected: usize,
) {
    let (logs, _guard) = Logs::capture();
    let rows = failing_rows(stage);
    let ingested = IngestedFile {
        file_id: Some("f1".to_owned()),
        vector_store_id: Some("vs-1".to_owned()),
    };
    let options = ingest_options(EMPTY_OPTIONS);
    let upload = uploaded("a.pdf", 12, "application/pdf");
    saved_calls(&rows, &ingested, &options, Some(&upload), None).await;
    assert_eq!(rows.calls().len(), calls_expected);
    assert!(logs.text().contains(&format!(
        "Failed to save vector store vs-1 to database: {message}"
    )));
}
