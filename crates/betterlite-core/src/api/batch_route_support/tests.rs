#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::batch_route_support::Settings;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::managed_resource_rows::files::ManagedFileTable;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::api::batch_records::LiteLLMBatchCreateRequest;
use betterlite_openai::batches::records::{BatchObject, BatchObjectKind, BatchStatus};
use chrono::{DateTime, TimeDelta, Utc};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Builder;

use crate::api::api_boundaries::{ApiLimitError, ApiLimits};
use crate::api::batch_managed_records::error::ManagedFileLookupError;
use crate::api::executed_batch_input::provider::FilesApiProbe;
use crate::api::executed_batch_input::row::proxy_exception_status;
use crate::api::executed_batch_runner::UPLOAD_GUIDANCE;
use crate::api::executed_batch_runner::ports::{RunnerClock, WallTime};
use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;

use super::error::BatchRouteSupportError;
use super::input::{
    BatchCredentials, BatchRouteSupportInput, CreateProviderBatchCall, FallbackCall,
    StoredBatchCall, StoredBatchRow,
};
use super::lookup::ManagedFileStorageLookup;
use super::provider::ProviderBatchCreate;
use super::result::{BatchFromDatabaseAnswer, BatchRouteSupportResult, RouteDiagnostic};
use super::runner::DATABASE_REQUIRED_MESSAGE;
use super::service::{BatchRouteSupport, PORT_DEADLINE};
use super::tags::MetadataError;

mod provider_batches;

fn request(source: &str) -> JsonObject {
    serde_json::from_str(source).expect("the request fixture is valid JSON")
}

fn credentials(source: &str) -> BatchCredentials {
    serde_json::from_str(source).expect("the credentials fixture is valid")
}

fn batch(status: BatchStatus) -> BatchObject {
    BatchObject {
        id: "litellm_batch_unified".to_owned(),
        completion_window: "24h".to_owned(),
        created_at: 1000,
        endpoint: "/v1/chat/completions".to_owned(),
        input_file_id: "file-input".to_owned(),
        object: BatchObjectKind::Batch,
        status,
        cancelled_at: None,
        cancelling_at: None,
        completed_at: None,
        error_file_id: None,
        errors: None,
        expired_at: None,
        expires_at: None,
        failed_at: None,
        finalizing_at: None,
        in_progress_at: None,
        metadata: None,
        model: Some("gpt-4o".to_owned()),
        output_file_id: None,
        request_counts: None,
        usage: None,
        provider_fields: <_>::default(),
    }
}

fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_700_000_000, 0).expect("the fixed now is valid")
}

fn aged(seconds: i64) -> StoredBatchRow {
    StoredBatchRow {
        updated_at: now().checked_sub_signed(TimeDelta::seconds(seconds)),
    }
}

fn timestamp_missing() -> StoredBatchRow {
    StoredBatchRow { updated_at: None }
}

fn stored(row: Option<StoredBatchRow>, batch: Option<BatchObject>) -> StoredBatchCall {
    StoredBatchCall {
        executed_batch: true,
        router_present: true,
        row,
        batch,
    }
}

fn aged_call(seconds: i64, status: BatchStatus) -> StoredBatchCall {
    stored(Some(aged(seconds)), Some(batch(status)))
}

fn database_call(call: StoredBatchCall) -> BatchRouteSupportInput {
    BatchRouteSupportInput::BatchFromDatabase { call }
}

fn settings(api_key: Option<&str>, openai_key: Option<&str>, env_key: Option<&str>) -> Settings {
    Settings {
        api_base: None,
        api_version: None,
        api_key: api_key.map(SecretString::from),
        openai_key: openai_key.map(SecretString::from),
        azure_key: None,
        azure_ad_token: None,
        organization: None,
        vertex_project: None,
        vertex_location: None,
        openai_base_url: None,
        openai_api_base: None,
        openai_api_key: env_key.map(SecretString::from),
        openai_organization: None,
        azure_api_base: None,
        azure_api_version: None,
        azure_openai_api_key: None,
        azure_api_key: None,
        vertexai_project: None,
        vertexai_location: None,
        vertexai_credentials: None,
    }
}

fn managed_file(storage_url: Option<&str>) -> ManagedFileTable {
    ManagedFileTable {
        unified_file_id: "litellm_file_lookup".to_owned(),
        file_object: None,
        model_mappings: BTreeMap::new(),
        flat_model_file_ids: Vec::new(),
        created_by: None,
        team_id: None,
        updated_by: None,
        storage_backend: None,
        storage_url: storage_url.map(str::to_owned),
    }
}

fn create_call() -> CreateProviderBatchCall {
    CreateProviderBatchCall {
        create_batch_data: serde_json::from_str(
            r#"{"completion_window": "24h", "endpoint": "/v1/chat/completions", "input_file_id": "litellm_file_stale", "model": "gpt-4o", "disable_fallbacks": false}"#,
        )
        .expect("the create data is valid"),
        input_file_id: "litellm_file_lookup".to_owned(),
        unified_file_id: "litellm_file_kept".to_owned(),
    }
}

fn block_on<Fut>(future: Fut) -> Fut::Output
where
    Fut: Future,
{
    Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("the test runtime builds")
        .block_on(future)
}

struct FakeProvider {
    requests: Mutex<Vec<serde_json::Map<String, serde_json::Value>>>,
    answer: BatchObject,
    refusal: Option<&'static str>,
    stranded: bool,
}

impl FakeProvider {
    fn new() -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            answer: batch(BatchStatus::Validating),
            refusal: None,
            stranded: false,
        }
    }

    fn requests(&self) -> Vec<serde_json::Map<String, serde_json::Value>> {
        self.requests
            .lock()
            .expect("the created requests are not poisoned")
            .clone()
    }
}

impl ProviderBatchCreate for FakeProvider {
    type Error = io::Error;

    fn create_batch(
        &self,
        request: serde_json::Map<String, serde_json::Value>,
    ) -> impl Future<Output = Result<BatchObject, io::Error>> + Send {
        self.requests
            .lock()
            .expect("the created requests are not poisoned")
            .push(request);
        let stranded = self.stranded;
        let refusal = self.refusal;
        let answer = self.answer.clone();
        async move {
            if stranded {
                return std::future::pending().await;
            }
            match refusal {
                Some(message) => Err(io::Error::other(message)),
                None => Ok(answer),
            }
        }
    }
}

struct FixedProbe {
    lacks: bool,
    keys: Mutex<Vec<Option<String>>>,
}

impl FixedProbe {
    fn seen_keys(&self) -> Vec<Option<String>> {
        self.keys
            .lock()
            .expect("the probe keys are not poisoned")
            .clone()
    }
}

#[async_trait]
impl FilesApiProbe for FixedProbe {
    async fn lacks_files_api(&self, _api_base: &str, api_key: Option<&str>) -> bool {
        self.keys
            .lock()
            .expect("the probe keys are not poisoned")
            .push(api_key.map(str::to_owned));
        self.lacks
    }
}

struct FixedClock {
    now: DateTime<Utc>,
    seconds: f64,
}

impl RunnerClock for FixedClock {
    fn wall_time(&self) -> WallTime {
        WallTime {
            seconds: self.seconds,
            whole_seconds: 0,
        }
    }

    fn utc_now(&self) -> DateTime<Utc> {
        self.now
    }

    fn monotonic_seconds(&self) -> f64 {
        self.seconds
    }
}

struct FakeFiles {
    found: Option<ManagedFileTable>,
    failing: bool,
    stranded: bool,
    asked: Mutex<Vec<String>>,
}

impl FakeFiles {
    fn answering(found: Option<ManagedFileTable>) -> Self {
        Self {
            found,
            failing: false,
            stranded: false,
            asked: Mutex::new(Vec::new()),
        }
    }

    fn failing() -> Self {
        Self {
            found: None,
            failing: true,
            stranded: false,
            asked: Mutex::new(Vec::new()),
        }
    }

    fn stranded() -> Self {
        Self {
            found: None,
            failing: false,
            stranded: true,
            asked: Mutex::new(Vec::new()),
        }
    }

    fn asked_ids(&self) -> Vec<String> {
        self.asked
            .lock()
            .expect("the asked ids are not poisoned")
            .clone()
    }
}

#[async_trait]
impl ManagedFileStorageLookup for FakeFiles {
    async fn find_by_unified_file_id(
        &self,
        unified_file_id: &str,
    ) -> Result<Option<ManagedFileTable>, ManagedFileLookupError> {
        self.asked
            .lock()
            .expect("the asked ids are not poisoned")
            .push(unified_file_id.to_owned());
        if self.stranded {
            return std::future::pending().await;
        }
        if self.failing {
            return Err(ManagedFileLookupError::Lookup(TableError::MissingRow));
        }
        let matching = self
            .found
            .as_ref()
            .filter(|row| row.unified_file_id == unified_file_id);
        Ok(matching.cloned())
    }
}

struct Deps {
    settings: Settings,
    provider: FakeProvider,
    files: Option<FakeFiles>,
    probe: FixedProbe,
    environment: BTreeMap<String, String>,
    catalog: Arc<ModelCatalog>,
    known: BTreeSet<String>,
    custom: BTreeSet<String>,
    limits: ApiLimits,
    deadline: Duration,
}

impl Deps {
    fn new(settings: Settings, files: Option<FakeFiles>) -> Self {
        Self::with_catalog(settings, files, Arc::new(ModelCatalog::default()))
    }

    fn with_bundled_catalog(settings: Settings, files: Option<FakeFiles>) -> Self {
        let mut bundled = BundledCatalog::default();
        let catalog = bundled.get();
        Self::with_catalog(settings, files, catalog)
    }

    fn with_catalog(
        settings: Settings,
        files: Option<FakeFiles>,
        catalog: Arc<ModelCatalog>,
    ) -> Self {
        Self {
            settings,
            provider: FakeProvider::new(),
            files,
            probe: FixedProbe {
                lacks: false,
                keys: Mutex::new(Vec::new()),
            },
            environment: BTreeMap::new(),
            catalog,
            known: BTreeSet::new(),
            custom: BTreeSet::new(),
            limits: ApiLimits::default(),
            deadline: PORT_DEADLINE,
        }
    }

    fn run(
        &self,
        input: &BatchRouteSupportInput,
    ) -> Result<BatchRouteSupportResult, BatchRouteSupportError<io::Error>> {
        let context = ResolutionContext {
            catalog: self.catalog.as_ref(),
            known_model_names: &self.known,
            custom_providers: &self.custom,
            environment: &self.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let clock = FixedClock {
            now: now(),
            seconds: 0.0,
        };
        let service = BatchRouteSupport {
            settings: &self.settings,
            provider: &self.provider,
            files: self
                .files
                .as_ref()
                .map(|files| files as &dyn ManagedFileStorageLookup),
            probe: &self.probe,
            resolution: &context,
            clock: &clock,
            limits: self.limits,
            deadline: self.deadline,
        };
        block_on(service.run(input))
    }
}

fn loaded(yaml: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader { lookup }.load(yaml)?;
    Ok(config.sections.batch_route_support)
}

fn read_setting(settings: &Settings, key: &str) -> Option<String> {
    let secret = match key {
        "litellm_settings.api_key" => settings.api_key.as_ref(),
        "litellm_settings.openai_key" => settings.openai_key.as_ref(),
        "env.OPENAI_API_KEY" => settings.openai_api_key.as_ref(),
        _ => panic!("{key} is not a batch route support setting"),
    };
    secret.map(|text| text.expose_secret().to_owned())
}

#[derive(Clone, Copy, Debug)]
enum Loaded {
    Value(&'static str),
    Unset,
    Error(&'static str),
}

#[rustfmt::skip]
#[rstest]
#[case::env_openai_api_key("litellm_settings: {}\n", &[("OPENAI_API_KEY", "sk-env")], "env.OPENAI_API_KEY", Loaded::Value("sk-env"))]
#[case::litellm_settings_api_key("litellm_settings:\n  api_key: sk-api\n", &[], "litellm_settings.api_key", Loaded::Value("sk-api"))]
#[case::litellm_settings_openai_key("litellm_settings:\n  openai_key: sk-openai\n", &[], "litellm_settings.openai_key", Loaded::Value("sk-openai"))]
#[case::explicit_api_key_wins_over_the_environment("litellm_settings:\n  api_key: sk-api\n", &[("OPENAI_API_KEY", "sk-env")], "litellm_settings.api_key", Loaded::Value("sk-api"))]
#[case::unset_defaults("litellm_settings: {}\n", &[], "env.OPENAI_API_KEY", Loaded::Unset)]
#[case::missing_environment_reference("litellm_settings:\n  openai_key: os.environ/GONE\n", &[], "litellm_settings.openai_key", Loaded::Error("missing_environment"))]
#[case::wrong_value_type("litellm_settings:\n  api_key: [not, text]\n", &[], "litellm_settings.api_key", Loaded::Error("yaml"))]
fn loads_settings(
    #[case] yaml: &str,
    #[case] environment: &[(&str, &str)],
    #[case] key: &str,
    #[case] expected: Loaded,
) {
    match (loaded(yaml, environment), expected) {
        (Ok(settings), Loaded::Value(text)) => {
            assert_eq!(read_setting(&settings, key).as_deref(), Some(text));
        }
        (Ok(settings), Loaded::Unset) => assert_eq!(read_setting(&settings, key), None),
        (Err(error), Loaded::Error(category)) => {
            assert_eq!(error.category(), category, "{error} is a {category} error");
        }
        (result, wanted) => panic!("{key}: expected {wanted:?}, got {result:?}"),
    }
}

const NOT_FOUND_MESSAGE: &str = "No such File object: file-abc";

#[derive(Clone, Copy, Debug, Default)]
struct FallbackSetup {
    requested_provider: Option<&'static str>,
    request_key: Option<&'static str>,
    config_api_key: Option<&'static str>,
    config_openai_key: Option<&'static str>,
    env_key: Option<&'static str>,
}

#[derive(Clone, Copy, Debug)]
enum FallbackExpectation {
    Served,
    NotFound,
}

fn fallback_input(setup: &FallbackSetup) -> BatchRouteSupportInput {
    BatchRouteSupportInput::OpenaiFallback {
        call: FallbackCall {
            requested_provider: setup.requested_provider.map(str::to_owned),
            api_key: setup.request_key.map(SecretString::from),
            not_found_message: NOT_FOUND_MESSAGE.to_owned(),
        },
    }
}

#[rustfmt::skip]
#[rstest]
#[case::named_provider_serves(FallbackSetup { requested_provider: Some("openai"), ..FallbackSetup::default() }, FallbackExpectation::Served)]
#[case::request_key_serves(FallbackSetup { request_key: Some("sk-request"), ..FallbackSetup::default() }, FallbackExpectation::Served)]
#[case::configured_api_key_serves(FallbackSetup { config_api_key: Some("sk-api"), ..FallbackSetup::default() }, FallbackExpectation::Served)]
#[case::configured_openai_key_serves(FallbackSetup { config_openai_key: Some("sk-openai"), ..FallbackSetup::default() }, FallbackExpectation::Served)]
#[case::environment_key_serves(FallbackSetup { env_key: Some("sk-env"), ..FallbackSetup::default() }, FallbackExpectation::Served)]
#[case::no_key_is_not_found(FallbackSetup::default(), FallbackExpectation::NotFound)]
#[case::empty_request_key_is_not_found(FallbackSetup { request_key: Some(""), ..FallbackSetup::default() }, FallbackExpectation::NotFound)]
#[case::empty_configured_key_is_not_found(FallbackSetup { config_api_key: Some(""), ..FallbackSetup::default() }, FallbackExpectation::NotFound)]
#[case::empty_configured_openai_key_is_not_found(FallbackSetup { config_openai_key: Some(""), ..FallbackSetup::default() }, FallbackExpectation::NotFound)]
#[case::empty_environment_key_is_not_found(FallbackSetup { env_key: Some(""), ..FallbackSetup::default() }, FallbackExpectation::NotFound)]
#[case::empty_named_provider_serves(FallbackSetup { requested_provider: Some(""), ..FallbackSetup::default() }, FallbackExpectation::Served)]
fn batch_openai_fallback_mis_7880(
    #[case] setup: FallbackSetup,
    #[case] expected: FallbackExpectation,
) {
    let deps = Deps::new(
        settings(setup.config_api_key, setup.config_openai_key, setup.env_key),
        None,
    );
    match (deps.run(&fallback_input(&setup)), expected) {
        (Ok(BatchRouteSupportResult::OpenaiFallback), FallbackExpectation::Served) => {}
        (Err(BatchRouteSupportError::Proxy(exception)), FallbackExpectation::NotFound) => {
            assert_eq!(proxy_exception_status(&exception), 404);
            assert_eq!(exception.error_type, "invalid_request_error");
            assert_eq!(exception.param, None);
            assert_eq!(exception.code, "404");
            assert_eq!(exception.message, NOT_FOUND_MESSAGE);
        }
        (result, wanted) => panic!("{setup:?}: expected {wanted:?}, got {result:?}"),
    }
}

#[derive(Clone, Copy, Debug)]
enum HookCase {
    RunnerSelection,
    Abandoned,
    Boundary,
    Fresh,
    Terminal,
    Validating,
    NotExecuted,
    NoRouter,
    NoBatch,
    NoRow,
    NoTimestamp,
    Finalizing,
    Cancelling,
    Failed,
    Cancelled,
    Expired,
}

fn hook_input(case: HookCase) -> BatchRouteSupportInput {
    match case {
        HookCase::RunnerSelection => BatchRouteSupportInput::ExecutedBatchRunner,
        HookCase::Abandoned => database_call(aged_call(181, BatchStatus::InProgress)),
        HookCase::Boundary => database_call(aged_call(180, BatchStatus::InProgress)),
        HookCase::Fresh => database_call(aged_call(0, BatchStatus::InProgress)),
        HookCase::Terminal => database_call(aged_call(181, BatchStatus::Completed)),
        HookCase::Validating => database_call(aged_call(181, BatchStatus::Validating)),
        HookCase::NotExecuted => database_call(StoredBatchCall {
            executed_batch: false,
            ..aged_call(181, BatchStatus::InProgress)
        }),
        HookCase::NoRouter => database_call(StoredBatchCall {
            router_present: false,
            ..aged_call(181, BatchStatus::InProgress)
        }),
        HookCase::NoBatch => database_call(stored(Some(aged(181)), None)),
        HookCase::NoRow => database_call(stored(None, Some(batch(BatchStatus::InProgress)))),
        HookCase::NoTimestamp => database_call(stored(
            Some(timestamp_missing()),
            Some(batch(BatchStatus::InProgress)),
        )),
        HookCase::Finalizing => database_call(aged_call(181, BatchStatus::Finalizing)),
        HookCase::Cancelling => database_call(aged_call(181, BatchStatus::Cancelling)),
        HookCase::Failed => database_call(aged_call(181, BatchStatus::Failed)),
        HookCase::Cancelled => database_call(aged_call(181, BatchStatus::Cancelled)),
        HookCase::Expired => database_call(aged_call(181, BatchStatus::Expired)),
    }
}

#[rustfmt::skip]
#[rstest]
#[case::runner_selection(HookCase::RunnerSelection, true)]
#[case::abandoned_batch(HookCase::Abandoned, true)]
#[case::boundary_is_not_lost(HookCase::Boundary, false)]
#[case::fresh_is_not_lost(HookCase::Fresh, false)]
#[case::terminal_batch_is_not_lost(HookCase::Terminal, false)]
#[case::validating_batch_is_lost(HookCase::Validating, true)]
#[case::not_executed_batch_is_kept(HookCase::NotExecuted, false)]
#[case::missing_router_keeps_the_batch(HookCase::NoRouter, false)]
#[case::missing_batch_is_kept(HookCase::NoBatch, false)]
#[case::missing_row_is_kept(HookCase::NoRow, false)]
#[case::missing_timestamp_is_kept(HookCase::NoTimestamp, false)]
#[case::failed_batch_is_not_lost(HookCase::Failed, false)]
#[case::cancelled_batch_is_not_lost(HookCase::Cancelled, false)]
#[case::expired_batch_is_not_lost(HookCase::Expired, false)]
#[case::finalizing_batch_is_lost(HookCase::Finalizing, true)]
#[case::cancelling_batch_is_lost(HookCase::Cancelling, true)]
fn batch_managed_hook_unavailable(#[case] case: HookCase, #[case] refused: bool) {
    let input = hook_input(case);
    if refused {
        match Deps::new(Settings::default(), None).run(&input) {
            Err(BatchRouteSupportError::Proxy(exception)) => {
                assert_eq!(proxy_exception_status(&exception), 400);
                assert_eq!(exception.error_type, "invalid_request_error");
                assert_eq!(exception.param, None);
                assert_eq!(exception.code, "400");
                assert_eq!(exception.message, DATABASE_REQUIRED_MESSAGE);
            }
            mutated => panic!("{case:?}: expected the runner refusal, got {mutated:?}"),
        }
        return;
    }
    let BatchRouteSupportInput::BatchFromDatabase { call } = &input else {
        panic!("{case:?} is not a stored batch case");
    };
    let expected = BatchFromDatabaseAnswer {
        row: call.row.clone(),
        batch: call.batch.clone(),
    };
    match Deps::new(Settings::default(), None).run(&input) {
        Ok(BatchRouteSupportResult::BatchFromDatabase(answer)) => assert_eq!(answer, expected),
        mutated => panic!("{case:?}: expected the stored pair kept, got {mutated:?}"),
    }
}

#[rustfmt::skip]
#[rstest]
#[case::absent_metadata("{}", None)]
#[case::null_metadata(r#"{"litellm_metadata": null}"#, None)]
#[case::request_tags(r#"{"litellm_metadata": {"tags": ["a", "b"]}}"#, Some(&["a", "b"][..]))]
#[case::key_tags(r#"{"litellm_metadata": {"user_api_key_auth_metadata": {"tags": ["key"]}}}"#, Some(&["key"][..]))]
#[case::request_tags_win(r#"{"litellm_metadata": {"tags": ["own"], "user_api_key_auth_metadata": {"tags": ["key"]}}}"#, Some(&["own"][..]))]
#[case::empty_request_tags_fall_through(r#"{"litellm_metadata": {"tags": [], "user_api_key_auth_metadata": {"tags": ["key"]}}}"#, Some(&["key"][..]))]
#[case::empty_key_tags_stay_empty(r#"{"litellm_metadata": {"user_api_key_auth_metadata": {"tags": []}}}"#, Some(&[][..]))]
#[case::non_list_tags_fall_through(r#"{"litellm_metadata": {"tags": "own", "user_api_key_auth_metadata": {"tags": ["key"]}}}"#, Some(&["key"][..]))]
#[case::non_string_entries_are_dropped(r#"{"litellm_metadata": {"tags": ["a", 1, null, true, ["x"], {"k": "v"}, "b"]}}"#, Some(&["a", "b"][..]))]
#[case::null_bytes_are_stripped(r#"{"litellm_metadata": {"tags": ["a\u0000b"]}}"#, Some(&["ab"][..]))]
#[case::empty_metadata_names_no_tags("{\"litellm_metadata\": {}}", None)]
#[case::non_object_key_metadata_names_no_tags(r#"{"litellm_metadata": {"user_api_key_auth_metadata": "key"}}"#, None)]
fn request_tags_follow_the_request_and_the_key(
    #[case] body: &str,
    #[case] expected: Option<&[&str]>,
) {
    let input = BatchRouteSupportInput::RequestTags {
        data: request(body),
    };
    match Deps::new(Settings::default(), None).run(&input) {
        Ok(BatchRouteSupportResult::RequestTags { tags }) => {
            let wanted =
                expected.map(|tags| tags.iter().map(|tag| (*tag).to_owned()).collect::<Vec<String>>());
            assert_eq!(tags, wanted, "{body}");
        }
        mutated => panic!("{body}: expected tags, got {mutated:?}"),
    }
}

#[test]
fn a_tags_value_that_is_not_an_object_is_refused() {
    let input = BatchRouteSupportInput::RequestTags {
        data: request(r#"{"litellm_metadata": ["tags"]}"#),
    };
    match Deps::new(Settings::default(), None).run(&input) {
        Err(BatchRouteSupportError::Metadata(error)) => {
            assert_eq!(
                error.to_string(),
                "the request's `litellm_metadata` must be an object"
            );
        }
        mutated => panic!("expected the metadata refusal, got {mutated:?}"),
    }
}

#[rustfmt::skip]
#[rstest]
#[case::existing_mapping_is_kept(r#"{"litellm_metadata": {"flag": true}}"#, r#"{"litellm_metadata": {"flag": true}}"#)]
#[case::missing_mapping_is_created(r#"{"messages": []}"#, r#"{"messages": [], "litellm_metadata": {}}"#)]
#[case::null_mapping_is_replaced(r#"{"litellm_metadata": null}"#, r#"{"litellm_metadata": {}}"#)]
fn litellm_metadata_of_keeps_creates_or_replaces(#[case] before: &str, #[case] after: &str) {
    let input = BatchRouteSupportInput::LitellmMetadataOf {
        data: request(before),
    };
    match Deps::new(Settings::default(), None).run(&input) {
        Ok(BatchRouteSupportResult::LitellmMetadataOf { data }) => {
            assert_eq!(data, request(after), "{before}");
        }
        mutated => panic!("{before}: expected the request mapping, got {mutated:?}"),
    }
}

#[test]
fn a_metadata_value_that_is_not_an_object_is_refused() {
    let input = BatchRouteSupportInput::LitellmMetadataOf {
        data: request(r#"{"litellm_metadata": "tags"}"#),
    };
    match Deps::new(Settings::default(), None).run(&input) {
        Err(BatchRouteSupportError::Metadata(error)) => {
            assert_eq!(
                error.to_string(),
                "the request's `litellm_metadata` must be an object"
            );
        }
        mutated => panic!("expected the metadata refusal, got {mutated:?}"),
    }
}

#[derive(Clone, Debug)]
struct ManagedFileSetup {
    credentials: BatchCredentials,
    lacks_files_api: bool,
    refused: bool,
}

#[rustfmt::skip]
#[rstest]
#[case::executed_provider_without_files_api(ManagedFileSetup { credentials: credentials(r#"{"model": "llama", "custom_llm_provider": "hosted_vllm", "api_base": "https://vllm.example"}"#), lacks_files_api: true, refused: true })]
#[case::executed_provider_with_files_api(ManagedFileSetup { credentials: credentials(r#"{"model": "llama", "custom_llm_provider": "hosted_vllm", "api_base": "https://vllm.example"}"#), lacks_files_api: false, refused: false })]
#[case::provider_that_is_not_executed(ManagedFileSetup { credentials: credentials(r#"{"model": "gpt-4o", "custom_llm_provider": "openai", "api_base": "https://api.openai.com/v1"}"#), lacks_files_api: true, refused: false })]
#[case::executed_provider_without_an_upstream(ManagedFileSetup { credentials: credentials(r#"{"model": "llama", "custom_llm_provider": "hosted_vllm"}"#), lacks_files_api: true, refused: false })]
fn input_file_management_depends_on_the_executed_provider(#[case] setup: ManagedFileSetup) {
    let mut deps = Deps::with_bundled_catalog(Settings::default(), None);
    deps.probe.lacks = setup.lacks_files_api;
    let input = BatchRouteSupportInput::InputFileMustBeManaged {
        model: "llama".to_owned(),
        credentials: setup.credentials.clone(),
    };
    match (deps.run(&input), setup.refused) {
        (Err(BatchRouteSupportError::Proxy(exception)), true) => {
            assert_eq!(proxy_exception_status(&exception), 400);
            assert_eq!(exception.code, "400");
            assert_eq!(exception.error_type, "invalid_request_error");
            assert_eq!(
                exception.message,
                format!(
                    "Batches for llama run inside betterlite, so the input file must be a betterlite managed file: {UPLOAD_GUIDANCE}"
                )
            );
        }
        (Ok(BatchRouteSupportResult::InputFileNeedNotBeManaged), false) => {}
        (mutated, refused) => panic!("{setup:?}: expected refused={refused}, got {mutated:?}"),
    }
}

#[rustfmt::skip]
#[rstest]
#[case::row_url(Some(FakeFiles::answering(Some(managed_file(Some("s3://bucket/input.jsonl"))))), Some("s3://bucket/input.jsonl"), false)]
#[case::empty_url(Some(FakeFiles::answering(Some(managed_file(Some(""))))), None, false)]
#[case::no_url(Some(FakeFiles::answering(Some(managed_file(None)))), None, false)]
#[case::no_row(Some(FakeFiles::answering(None)), None, false)]
#[case::no_database(None, None, false)]
#[case::failed_lookup(Some(FakeFiles::failing()), None, true)]
fn managed_file_storage_resolution(
    #[case] files: Option<FakeFiles>,
    #[case] expected: Option<&'static str>,
    #[case] warned: bool,
) {
    let deps = Deps::new(Settings::default(), files);
    let input = BatchRouteSupportInput::ResolveInputFileStorageUrl {
        input_file_id: "litellm_file_lookup".to_owned(),
    };
    match deps.run(&input) {
        Ok(BatchRouteSupportResult::ResolvedInputFileStorageUrl(answer)) => {
            assert_eq!(answer.url.as_deref(), expected);
            assert_eq!(answer.diagnostics.len(), usize::from(warned));
            if warned {
                assert_eq!(
                    answer.diagnostics,
                    vec![RouteDiagnostic {
                        level: DiagnosticLevel::Warning,
                        message: "create_batch: managed file lookup failed for litellm_file_lookup: the managed-file row lookup failed".to_owned(),
                    }]
                );
            }
        }
        mutated => panic!("expected the storage url answer, got {mutated:?}"),
    }
}

#[test]
fn a_provider_batch_uses_the_managed_storage_url() {
    let files = FakeFiles::answering(Some(managed_file(Some("s3://bucket/input.jsonl"))));
    let deps = Deps::new(Settings::default(), Some(files));
    let input = BatchRouteSupportInput::CreateProviderBatch {
        call: create_call(),
    };
    match deps.run(&input) {
        Ok(BatchRouteSupportResult::CreatedProviderBatch(created)) => {
            assert_eq!(created.batch.input_file_id, "litellm_file_lookup");
            assert_eq!(created.unified_file_id, "litellm_file_kept");
            assert!(created.diagnostics.is_empty());
        }
        mutated => panic!("expected the provider batch, got {mutated:?}"),
    }
    let files = deps.files.as_ref().expect("the fake files are present");
    assert_eq!(files.asked_ids(), vec!["litellm_file_lookup".to_owned()]);
    let requests = deps.provider.requests();
    assert_eq!(requests.len(), 1);
    let sent = &requests[0];
    assert_eq!(
        sent.get("input_file_id").and_then(|value| value.as_str()),
        Some("s3://bucket/input.jsonl")
    );
    assert_eq!(
        sent.get("disable_fallbacks")
            .and_then(|value| value.as_bool()),
        Some(true)
    );
    assert_eq!(
        sent.get("model").and_then(|value| value.as_str()),
        Some("gpt-4o")
    );
    assert_eq!(
        sent.get("completion_window")
            .and_then(|value| value.as_str()),
        Some("24h")
    );
}

#[test]
fn a_provider_batch_keeps_the_original_id_without_a_storage_url() {
    let deps = Deps::new(Settings::default(), None);
    let input = BatchRouteSupportInput::CreateProviderBatch {
        call: create_call(),
    };
    match deps.run(&input) {
        Ok(BatchRouteSupportResult::CreatedProviderBatch(created)) => {
            assert_eq!(created.batch.input_file_id, "litellm_file_lookup");
            assert!(created.diagnostics.is_empty());
        }
        mutated => panic!("expected the provider batch, got {mutated:?}"),
    }
    let requests = deps.provider.requests();
    assert_eq!(
        requests[0]
            .get("input_file_id")
            .and_then(|value| value.as_str()),
        Some("litellm_file_lookup")
    );
}

#[test]
fn a_provider_batch_failure_is_carried() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.provider.refusal = Some("the router refused the batch create");
    let input = BatchRouteSupportInput::CreateProviderBatch {
        call: create_call(),
    };
    match deps.run(&input) {
        Err(BatchRouteSupportError::Provider {
            diagnostics,
            source,
        }) => {
            assert_eq!(source.to_string(), "the router refused the batch create");
            assert!(diagnostics.is_empty());
        }
        mutated => panic!("expected the provider failure, got {mutated:?}"),
    }
}

#[test]
fn the_credentials_debug_hides_the_api_key() {
    let input: BatchRouteSupportInput = serde_json::from_str(
        r#"{"op": "input_file_must_be_managed", "model": "llama", "credentials": {"model": "llama", "api_base": "https://vllm.example", "api_key": "sk-secret"}}"#,
    )
    .expect("the input fixture is valid");
    let debug = format!("{input:?}");
    assert!(!debug.contains("sk-secret"), "{debug}");
    assert!(debug.contains("REDACTED"), "{debug}");
}

#[test]
fn the_api_key_reaches_the_files_probe() {
    let deps = Deps::with_bundled_catalog(Settings::default(), None);
    let input = BatchRouteSupportInput::InputFileMustBeManaged {
        model: "llama".to_owned(),
        credentials: credentials(
            r#"{"model": "llama", "custom_llm_provider": "hosted_vllm", "api_base": "https://vllm.example", "api_key": "sk-secret"}"#,
        ),
    };
    let result = deps.run(&input);
    assert!(
        matches!(
            &result,
            Ok(BatchRouteSupportResult::InputFileNeedNotBeManaged)
        ),
        "{result:?}"
    );
    assert_eq!(deps.probe.seen_keys(), vec![Some("sk-secret".to_owned())]);
}

#[test]
fn a_request_over_the_byte_limit_is_refused() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: 8,
        max_event_bytes: 8,
        max_items: 8,
    };
    let input = BatchRouteSupportInput::RequestTags {
        data: request(r#"{"litellm_metadata": {"tags": ["a"]}}"#),
    };
    match deps.run(&input) {
        Err(BatchRouteSupportError::Limits(ApiLimitError::JsonTooLarge { observed, limit })) => {
            assert_eq!(limit, 8);
            assert!(observed > limit, "{observed} is over {limit}");
        }
        mutated => panic!("expected the byte refusal, got {mutated:?}"),
    }
}

#[test]
fn metadata_over_the_byte_limit_is_not_cloned() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: 8,
        max_event_bytes: 8,
        max_items: 8,
    };
    let input = BatchRouteSupportInput::LitellmMetadataOf {
        data: request(r#"{"messages": []}"#),
    };
    match deps.run(&input) {
        Err(BatchRouteSupportError::Limits(ApiLimitError::JsonTooLarge { limit, .. })) => {
            assert_eq!(limit, 8)
        }
        mutated => panic!("expected the byte refusal, got {mutated:?}"),
    }
}

#[test]
fn tags_over_the_item_limit_are_refused() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: 1024,
        max_event_bytes: 1024,
        max_items: 2,
    };
    let input = BatchRouteSupportInput::RequestTags {
        data: request(r#"{"litellm_metadata": {"tags": ["a", "b", "c"]}}"#),
    };
    match deps.run(&input) {
        Err(BatchRouteSupportError::Metadata(MetadataError::Limits(
            ApiLimitError::TooManyItems { observed, limit },
        ))) => {
            assert_eq!(observed, 3);
            assert_eq!(limit, 2);
        }
        mutated => panic!("expected the item refusal, got {mutated:?}"),
    }
}

#[test]
fn tags_at_the_item_limit_are_kept() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.limits = ApiLimits {
        max_json_bytes: 1024,
        max_event_bytes: 1024,
        max_items: 2,
    };
    let input = BatchRouteSupportInput::RequestTags {
        data: request(r#"{"litellm_metadata": {"tags": ["a", "b"]}}"#),
    };
    match deps.run(&input) {
        Ok(BatchRouteSupportResult::RequestTags { tags }) => {
            assert_eq!(tags, Some(vec!["a".to_owned(), "b".to_owned()]));
        }
        mutated => panic!("expected the tags, got {mutated:?}"),
    }
}
