use std::error::Error as _;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_core::skills::store::repository::{SkillRepository as _, SkillWrite};
use betterlite_core::skills::store::{HostedSkillStore, SkillIdSource, SkillPage};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::managed_resource_rows::skills::SkillTable;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::schema_identity_history::SCHEMA_UPDATE;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{
    GenericClient as _, Manager, Pool, PoolError, Runtime, TimeoutType, Timeouts,
};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::time::error::Elapsed;
use tokio_postgres::NoTls;
use tokio_postgres::error::SqlState;

use super::super::lookup::SkillsLookup;
use super::super::repository::OwnedSkillRepository;
use super::super::skills_hook;
use super::support::{
    archived, caller, capture, empty_config, manual_hook, no_database_config, object, principal,
};
use crate::guardrails::callback_caps::traits::{PreCallReturn, ProxyCallback as _};
use crate::routes::tests::state_for;
use crate::server::chat_setup::vertex_embedding::media_clock;

const EMPTY_SCHEMA: &str = r#"{"type":"object","properties":{},"required":[]}"#;
const CODE_SCHEMA: &str = r#"{"type":"object","properties":{"code":{"type":"string","description":"Python code to execute"}},"required":["code"]}"#;
const CODE_EXECUTION_DESCRIPTION: &str = "Execute Python code in a sandboxed environment. Use this to run code that generates files, processes data, or performs computations. Generated files will be returned directly.";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database(max_size: usize) -> (PostgresFixture, Pool) {
    database_with_wait(max_size, None).await
}

async fn database_with_wait(max_size: usize, wait_millis: Option<u64>) -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["skills-hook"])
        .url
        .map(SecretString::from);
    let schema = from_utf8(SCHEMA_UPDATE.bytes).unwrap().to_owned();
    let mut task = PostgresFixture::provision_with_statements(url.as_ref(), vec![schema]);
    let fixture = task.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let manager = Manager::new(config, NoTls);
    let builder = Pool::builder(manager)
        .max_size(max_size)
        .runtime(Runtime::Tokio1);
    let configured = match wait_millis {
        Some(millis) => builder.timeouts(Timeouts::wait_millis(millis)),
        None => builder,
    };
    let pool = configured.build().unwrap();
    (fixture, pool)
}

async fn close(fixture: PostgresFixture, pool: Pool) {
    pool.close();
    fixture.close_async().await.unwrap();
}

fn owned_repository(pool: &Pool, lookup_timeout: Duration) -> OwnedSkillRepository {
    OwnedSkillRepository {
        database: Some(Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        })),
        replica_availability: Availability::default(),
        lookup_timeout,
    }
}

fn skill_write(skill_id: &str, title: &str, encoded: &str) -> SkillWrite {
    SkillWrite {
        skill_id: skill_id.to_owned(),
        display_title: Some(title.to_owned()),
        description: Some("Stored description".to_owned()),
        instructions: Some("Use the skill.".to_owned()),
        source: "custom".to_owned(),
        metadata: None,
        file_content: Some(encoded.to_owned()),
        file_name: Some("skill.zip".to_owned()),
        file_type: Some("application/zip".to_owned()),
        created_by: "alice".to_owned(),
        updated_by: "alice".to_owned(),
    }
}

async fn seed_skill(pool: &Pool, write: SkillWrite) -> SkillTable {
    let repository = owned_repository(pool, Duration::from_secs(5));
    repository.create(write).await.unwrap()
}

async fn assert_postgres_wraps(pool: &Pool, skill_id: &str, encoded: &str) {
    let client = pool.get().await.unwrap();
    let row = client
        .query_one(
            "SELECT encode(file_content, 'base64')::text FROM \"LiteLLM_SkillsTable\" WHERE skill_id = $1",
            &[&skill_id],
        )
        .await
        .unwrap();
    let raw: String = row.get(0);
    assert!(raw.contains('\n'));
    let stripped: String = raw
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .collect();
    assert_eq!(stripped, encoded);
}

fn parse_json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn expected_state() -> JsonValue {
    let mut entries = JsonMap::new();
    entries.insert(
        "SKILL.md".to_owned(),
        JsonValue::String(STANDARD.encode("# Demo\n\nUse the skill.")),
    );
    entries.insert(
        "core/run.py".to_owned(),
        JsonValue::String(STANDARD.encode("print('ok')")),
    );
    let mut files = JsonMap::new();
    files.insert("litellm_skill_demo".to_owned(), JsonValue::Object(entries));
    let mut state = JsonMap::new();
    state.insert(
        "_litellm_code_execution_enabled".to_owned(),
        JsonValue::Bool(true),
    );
    state.insert("_skill_files".to_owned(), JsonValue::Object(files));
    JsonValue::Object(state)
}

fn assert_tool(tool: &JsonValue, name: &str, description: &str, schema: &str) {
    assert_eq!(tool.get("name").and_then(JsonValue::as_str), Some(name));
    assert_eq!(
        tool.get("description").and_then(JsonValue::as_str),
        Some(description)
    );
    let expected = parse_json(schema);
    assert_eq!(tool.get("input_schema"), Some(&expected));
}

fn assert_injected_payload(data: &JsonMap) {
    assert!(data.get("container").is_none());
    assert_eq!(
        data.get("system").and_then(JsonValue::as_str),
        Some("---\n\n# Available Skills\n\n## Skill: Demo Skill\n\n# Demo\n\nUse the skill.")
    );
    let tools = data.get("tools").and_then(JsonValue::as_array).unwrap();
    assert_eq!(tools.len(), 2_usize);
    assert_tool(
        &tools[0],
        "litellm_skill_demo",
        "Use the skill.",
        EMPTY_SCHEMA,
    );
    assert_tool(
        &tools[1],
        "litellm_code_execution",
        CODE_EXECUTION_DESCRIPTION,
        CODE_SCHEMA,
    );
    let state = expected_state();
    assert_eq!(data.get("_litellm_skills_state"), Some(&state));
}

async fn assert_repository_pages(repository: &OwnedSkillRepository, encoded: &str) {
    let owned = repository
        .find_many(SkillPage::default(), Some(vec!["alice".to_owned()]))
        .await
        .unwrap();
    assert_eq!(owned.len(), 1_usize);
    assert_eq!(owned[0].skill_id, "litellm_skill_wrapped");
    assert_eq!(owned[0].file_content.as_deref(), Some(encoded));
    let other = repository
        .find_many(SkillPage::default(), Some(vec!["bob".to_owned()]))
        .await
        .unwrap();
    assert!(other.is_empty());
    let all = repository
        .find_many(SkillPage::default(), None)
        .await
        .unwrap();
    assert_eq!(all.len(), 1_usize);
    assert_eq!(all[0].file_content.as_deref(), Some(encoded));
}

fn assert_pool_wait_timeout(error: &TableError) {
    assert!(matches!(
        error,
        TableError::Database(DbError::Pool {
            source: PoolFailure {
                driver: PoolError::Timeout(TimeoutType::Wait),
            },
        })
    ));
}

fn assert_query_canceled(error: &TableError) {
    let TableError::Database(DbError::SqlState { code, .. }) = error else {
        panic!("the stalled skill lookup did not report a canceled statement: {error}");
    };
    assert_eq!(code, &SqlState::QUERY_CANCELED);
}

#[tokio::test]
async fn skills_database_hook_injects_real_zip_and_enables_code_execution() {
    let (fixture, pool) = database(2).await;
    let archive = archived(&[
        ("skill/SKILL.md", b"# Demo\n\nUse the skill."),
        ("skill/core/run.py", b"print('ok')"),
    ]);
    let encoded = STANDARD.encode(&archive);
    let created = seed_skill(
        &pool,
        skill_write("litellm_skill_demo", "Demo Skill", &encoded),
    )
    .await;
    assert_eq!(created.file_content.as_deref(), Some(encoded.as_str()));
    assert_postgres_wraps(&pool, "litellm_skill_demo", &encoded).await;
    let mut config = empty_config();
    config.sections.database_urls.config_url = Some(fixture.options.url.clone());
    let state = state_for(&config);
    let hook = skills_hook(&state);
    let (logs, _guard) = capture();
    let mut data = object(
        r#"{"model":"claude-3-haiku-20240307","max_tokens":16,"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_demo"}]}}"#,
    );
    let outcome = hook
        .pre_call(
            &caller("alice"),
            &mut data,
            HookCallType::Known(CallType::AnthropicMessages),
        )
        .await
        .unwrap();
    assert_eq!(outcome, PreCallReturn::Unchanged);
    assert!(logs.warnings().is_empty());
    assert_injected_payload(&data);
    drop(hook);
    drop(state);
    close(fixture, pool).await;
}

#[tokio::test]
async fn skills_database_repository_strips_postgres_base64_line_wraps() {
    let (fixture, pool) = database(2).await;
    let payload = (0_u8..120_u8).collect::<Vec<u8>>();
    let encoded = STANDARD.encode(&payload);
    let repository = owned_repository(&pool, Duration::from_secs(5));
    let created = repository
        .create(skill_write("litellm_skill_wrapped", "Wrapped", &encoded))
        .await
        .unwrap();
    assert_eq!(created.skill_id, "litellm_skill_wrapped");
    assert_eq!(created.display_title.as_deref(), Some("Wrapped"));
    assert_eq!(created.source, "custom");
    assert_eq!(created.created_by.as_deref(), Some("alice"));
    assert_eq!(created.file_content.as_deref(), Some(encoded.as_str()));
    assert_postgres_wraps(&pool, "litellm_skill_wrapped", &encoded).await;
    let found = repository
        .find_unique("litellm_skill_wrapped")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.file_content.as_deref(), Some(encoded.as_str()));
    assert_repository_pages(&repository, &encoded).await;
    repository.delete("litellm_skill_wrapped").await.unwrap();
    assert!(
        repository
            .find_unique("litellm_skill_wrapped")
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        repository
            .delete("litellm_skill_wrapped")
            .await
            .unwrap_err(),
        TableError::MissingRow
    ));
    drop(repository);
    close(fixture, pool).await;
}

#[tokio::test]
async fn skills_database_lookup_surfaces_a_pool_wait_timeout() {
    let (fixture, pool) = database_with_wait(1, Some(50)).await;
    let held = pool.get().await.unwrap();
    let repository = owned_repository(&pool, Duration::from_secs(5));
    let error = repository
        .find_unique("litellm_skill_missing")
        .await
        .unwrap_err();
    assert_pool_wait_timeout(&error);
    drop(repository);
    drop(held);
    close(fixture, pool).await;
}

#[tokio::test]
async fn skills_database_lookup_times_out_a_stalled_query() {
    let (fixture, pool) = database(2).await;
    let blocker = pool.get().await.unwrap();
    blocker.batch_execute("BEGIN").await.unwrap();
    blocker
        .batch_execute("LOCK TABLE \"LiteLLM_SkillsTable\" IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let repository = owned_repository(&pool, Duration::from_millis(50));
    let error = repository
        .find_unique("litellm_skill_missing")
        .await
        .unwrap_err();
    assert_query_canceled(&error);
    let observer = pool.get().await.unwrap();
    let waiting: i64 = observer
        .query_one(
            "SELECT count(*)::bigint FROM pg_stat_activity \
             WHERE datname = current_database() AND pid <> pg_backend_pid() \
             AND wait_event_type = 'Lock' AND query ILIKE '%LiteLLM_SkillsTable%'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(waiting, 0_i64);
    drop(observer);
    blocker.batch_execute("ROLLBACK").await.unwrap();
    drop(repository);
    drop(blocker);
    close(fixture, pool).await;
}

#[tokio::test]
async fn skills_lookup_timeout_retains_elapsed_cause() {
    let (fixture, pool) = database(1).await;
    let held = pool.get().await.unwrap();
    let repository = owned_repository(&pool, Duration::from_secs(5));
    let ids: SkillIdSource = Arc::new(|| "00000000-0000-4000-8000-000000000000".to_owned());
    let hosted = HostedSkillStore::new(repository, ids, media_clock()).unwrap();
    let lookup = SkillsLookup {
        store: Some(hosted),
        lookup_timeout: Duration::from_millis(50),
    };
    let Some(store) = lookup.store.as_ref() else {
        panic!("the skill lookup has no store");
    };
    let error = lookup
        .lookup(store, "litellm_skill_missing", &principal())
        .await
        .unwrap_err();
    assert_eq!(error.skill_id, "litellm_skill_missing");
    assert_eq!(error.deadline, Duration::from_millis(50));
    assert_eq!(
        error.to_string(),
        "the skill lookup for litellm_skill_missing did not answer within 50ms"
    );
    let Some(retained) = error.source() else {
        panic!("the lookup timeout did not retain its elapsed cause");
    };
    assert!(retained.downcast_ref::<Elapsed>().is_some());
    drop(lookup);
    drop(held);
    close(fixture, pool).await;
}

#[tokio::test]
async fn skills_database_hook_timeout_warns_and_falls_back() {
    let (fixture, pool) = database(1).await;
    let held = pool.get().await.unwrap();
    let repository = owned_repository(&pool, Duration::from_secs(5));
    let ids: SkillIdSource = Arc::new(|| "00000000-0000-4000-8000-000000000000".to_owned());
    let store = HostedSkillStore::new(repository, ids, media_clock()).unwrap();
    let lookup = SkillsLookup {
        store: Some(store),
        lookup_timeout: Duration::from_millis(50),
    };
    let state = state_for(&no_database_config());
    let hook = manual_hook(&state, lookup);
    let (logs, _guard) = capture();
    let mut data = object(
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_missing"}]}}"#,
    );
    let before = data.clone();
    let outcome = hook
        .pre_call(
            &caller("alice"),
            &mut data,
            HookCallType::Known(CallType::Completion),
        )
        .await
        .unwrap();
    assert_eq!(outcome, PreCallReturn::Unchanged);
    assert_eq!(data, before);
    let warnings = logs.warnings();
    assert!(
        warnings
            .iter()
            .any(|warning| warning == "LiteLLMSkillsHandler: Error fetching skill")
    );
    assert!(warnings.iter().any(|warning| warning
        == "SkillsInjectionHook: Skill 'litellm_skill_missing' not found in LiteLLM DB"));
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("SkillsInjectionHook: Error fetching skill"))
    );
    drop(hook);
    drop(state);
    drop(held);
    close(fixture, pool).await;
}
