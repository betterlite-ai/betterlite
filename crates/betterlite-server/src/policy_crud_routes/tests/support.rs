use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::panic::{AssertUnwindSafe, resume_unwind};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::policy_persistence::attachment_row::{AttachmentRow, AttachmentTableSource};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::pipeline::{PipelineAction, PipelineMode, PipelineStep};
use betterlite_policy::records::JsonObject;
use betterlite_policy::registry::{
    PolicyRegistry, RawGuardrailLists, RawGuardrails, RawPipeline, RawPolicy,
};
use betterlite_policy::row_adapter::{
    PolicyClause, PolicyOrder, PolicyRow, PolicySort, PolicyTable, PolicyTableSource,
};
use betterlite_policy::validation::PolicyValidator;
use betterlite_policy::validation::lookup::{AliasDatabase, ModelRouter, NoDatabase, NoRouter};
use betterlite_policy::values::{ModelPatterns, PolicyAttachment, PolicyCondition};
use betterlite_postgres_fixture::connection::PostgresFixture;
use chrono::{DateTime, NaiveDateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::FutureExt as _;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::policy_crud_routes::routes::routes;
use crate::policy_crud_routes::{
    PolicyCrudClient, PolicyCrudDatabase, PolicyCrudRouter, PolicyCrudState,
};

#[derive(Clone)]
pub(crate) struct TestDatabase {
    pub(crate) pool: Pool,
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_PolicyTable" (
    "policy_id" TEXT NOT NULL,
    "policy_name" TEXT NOT NULL,
    "version_number" INTEGER NOT NULL DEFAULT 1,
    "version_status" TEXT NOT NULL DEFAULT 'production',
    "parent_version_id" TEXT,
    "is_latest" BOOLEAN NOT NULL DEFAULT TRUE,
    "published_at" TIMESTAMP(3),
    "production_at" TIMESTAMP(3),
    "inherit" TEXT,
    "description" TEXT,
    "guardrails_add" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "guardrails_remove" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "condition" JSONB DEFAULT '{}',
    "pipeline" JSONB,
    "created_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "updated_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "created_by" TEXT,
    "updated_by" TEXT,
    CONSTRAINT "LiteLLM_PolicyTable_pkey" PRIMARY KEY ("policy_id")
);
CREATE UNIQUE INDEX "LiteLLM_PolicyTable_policy_name_version_number_key"
    ON "LiteLLM_PolicyTable" ("policy_name", "version_number");
CREATE TABLE "LiteLLM_PolicyAttachmentTable" (
    "attachment_id" TEXT NOT NULL,
    "policy_name" TEXT NOT NULL,
    "scope" TEXT,
    "teams" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "keys" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "models" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "tags" TEXT[] DEFAULT ARRAY[]::TEXT[],
    "priority" INTEGER,
    "is_default" BOOLEAN NOT NULL DEFAULT FALSE,
    "created_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "updated_at" TIMESTAMP(3) NOT NULL DEFAULT CURRENT_TIMESTAMP,
    "created_by" TEXT,
    "updated_by" TEXT,
    CONSTRAINT "LiteLLM_PolicyAttachmentTable_pkey" PRIMARY KEY ("attachment_id")
);
"#;

const POLICY_SELECT: &str = r#"SELECT "policy_id", "policy_name", "version_number", "version_status",
    "parent_version_id", "is_latest", "published_at", "production_at", "inherit", "description",
    "guardrails_add", "guardrails_remove", "condition"::text AS "condition", "pipeline"::text AS "pipeline",
    "created_at", "updated_at", "created_by", "updated_by" FROM "LiteLLM_PolicyTable""#;

const ATTACHMENT_SELECT: &str = r#"SELECT "attachment_id", "policy_name", "scope", "teams", "keys",
    "models", "tags", "priority", "is_default", "created_at", "updated_at", "created_by", "updated_by"
    FROM "LiteLLM_PolicyAttachmentTable""#;

const POLICY_COLUMNS: &[(&str, &str)] = &[
    ("policy_id", "text"),
    ("policy_name", "text"),
    ("version_number", "integer"),
    ("version_status", "text"),
    ("parent_version_id", "text"),
    ("is_latest", "boolean"),
    ("published_at", "timestamp(3)"),
    ("production_at", "timestamp(3)"),
    ("inherit", "text"),
    ("description", "text"),
    ("guardrails_add", "text[]"),
    ("guardrails_remove", "text[]"),
    ("condition", "jsonb"),
    ("pipeline", "jsonb"),
    ("created_at", "timestamp(3)"),
    ("updated_at", "timestamp(3)"),
    ("created_by", "text"),
    ("updated_by", "text"),
];

const ATTACHMENT_COLUMNS: &[(&str, &str)] = &[
    ("attachment_id", "text"),
    ("policy_name", "text"),
    ("scope", "text"),
    ("teams", "text[]"),
    ("keys", "text[]"),
    ("models", "text[]"),
    ("tags", "text[]"),
    ("priority", "integer"),
    ("is_default", "boolean"),
    ("created_at", "timestamp(3)"),
    ("updated_at", "timestamp(3)"),
    ("created_by", "text"),
    ("updated_by", "text"),
];

// every test gets its own database, and a failed assertion still drops it
pub(crate) async fn with_database<Body_, Fut>(body: Body_)
where
    Body_: FnOnce(TestDatabase) -> Fut,
    Fut: Future<Output = ()>,
{
    let url = Environment::parse_from(["policy-crud-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), vec![SCHEMA.to_owned()])
        .resolve()
        .await
        .expect("a provisioned database");
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(2)
        .build()
        .expect("a connection pool");
    let outcome = AssertUnwindSafe(body(TestDatabase { pool: pool.clone() }))
        .catch_unwind()
        .await;
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
    if let Err(payload) = outcome {
        resume_unwind(payload);
    }
}

impl TestDatabase {
    pub(crate) async fn execute(&self, sql: &str) {
        let client = self.pool.get().await.expect("a pooled client");
        client
            .batch_execute(sql)
            .await
            .expect("the fixture SQL runs");
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum TestDbError {
    #[error(transparent)]
    Postgres(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("no row in {0}")]
    NoRow(String),
}

fn sql_text(value: &str) -> String {
    value.replace('\'', "''")
}

fn value_expression(cast: &str, value: Option<&str>) -> String {
    let Some(value) = value else {
        return "NULL".to_owned();
    };
    match cast {
        "text[]" => format!(
            "ARRAY(SELECT jsonb_array_elements_text('{}'::jsonb))",
            sql_text(value)
        ),
        other => format!("('{}'::{other})", sql_text(value)),
    }
}

fn sql_value(value: &JsonValue) -> Result<Option<String>, TestDbError> {
    match value {
        JsonValue::Null => Ok(None),
        JsonValue::Bool(flag) => Ok(Some(flag.to_string())),
        JsonValue::Number(number) => Ok(Some(number.to_string())),
        JsonValue::String(text) => Ok(Some(text.clone())),
        JsonValue::Array(_) | JsonValue::Object(_) => Ok(Some(serde_json::to_string(value)?)),
    }
}

fn insert_statement(
    table: &str,
    data: &PolicyClause,
    columns: &[(&str, &str)],
) -> Result<String, TestDbError> {
    let mut names = Vec::new();
    let mut expressions = Vec::new();
    for (column, cast) in columns {
        let Some(value) = data.get(*column) else {
            continue;
        };
        let literal = sql_value(value)?;
        names.push(format!("\"{column}\""));
        expressions.push(value_expression(cast, literal.as_deref()));
    }
    Ok(format!(
        "INSERT INTO \"{table}\" ({}) VALUES ({})",
        names.join(", "),
        expressions.join(", ")
    ))
}

fn update_statement(
    table: &str,
    data: &PolicyClause,
    filter: &PolicyClause,
    columns: &[(&str, &str)],
) -> Result<String, TestDbError> {
    let mut assignments = Vec::new();
    for (column, cast) in columns {
        let Some(value) = data.get(*column) else {
            continue;
        };
        let literal = sql_value(value)?;
        assignments.push(format!(
            "\"{column}\" = {}",
            value_expression(cast, literal.as_deref())
        ));
    }
    let (column, value) = filter.iter().next().expect("a filter field");
    let literal = sql_value(value)?;
    Ok(format!(
        "UPDATE \"{table}\" SET {} WHERE \"{column}\" = {}",
        assignments.join(", "),
        value_expression("text", literal.as_deref())
    ))
}

fn delete_statement(table: &str, filter: &PolicyClause) -> Result<String, TestDbError> {
    let (column, value) = filter.iter().next().expect("a filter field");
    let literal = sql_value(value)?;
    Ok(format!(
        "DELETE FROM \"{table}\" WHERE \"{column}\" = {}",
        value_expression("text", literal.as_deref())
    ))
}

fn merge_row<Row>(existing: &Row, data: &PolicyClause) -> Result<Row, TestDbError>
where
    Row: Serialize + DeserializeOwned,
{
    let text = serde_json::to_string(existing)?;
    let mut clause = serde_json::from_str::<PolicyClause>(&text)?;
    for (key, value) in data {
        clause.insert(key.clone(), value.clone());
    }
    let merged = serde_json::to_string(&clause)?;
    Ok(serde_json::from_str(&merged)?)
}

fn row_matches<Row>(row: &Row, filter: &PolicyClause) -> bool
where
    Row: Serialize,
{
    let text = serde_json::to_string(row).expect("a row serializes");
    let clause = serde_json::from_str::<PolicyClause>(&text).expect("a row clause decodes");
    filter
        .iter()
        .all(|(key, expected)| clause.get(key) == Some(expected))
}

async fn pg_read<Row>(
    pool: &Pool,
    select: &str,
    decode: fn(&tokio_postgres::Row) -> Result<Row, TestDbError>,
) -> Result<Vec<Row>, TestDbError> {
    let client = pool.get().await.expect("a pooled client");
    let rows = client.query(select, &[]).await?;
    rows.iter().map(decode).collect()
}

async fn pg_insert(
    pool: &Pool,
    table: &str,
    data: &PolicyClause,
    columns: &[(&str, &str)],
) -> Result<(), TestDbError> {
    let sql = insert_statement(table, data, columns)?;
    let client = pool.get().await.expect("a pooled client");
    client.batch_execute(&sql).await?;
    Ok(())
}

async fn pg_update(
    pool: &Pool,
    table: &str,
    data: &PolicyClause,
    filter: &PolicyClause,
    columns: &[(&str, &str)],
) -> Result<(), TestDbError> {
    let sql = update_statement(table, data, filter, columns)?;
    let client = pool.get().await.expect("a pooled client");
    client.batch_execute(&sql).await?;
    Ok(())
}

async fn pg_delete(pool: &Pool, table: &str, filter: &PolicyClause) -> Result<(), TestDbError> {
    let sql = delete_statement(table, filter)?;
    let client = pool.get().await.expect("a pooled client");
    client.batch_execute(&sql).await?;
    Ok(())
}

fn decode_json_column(
    row: &tokio_postgres::Row,
    column: &str,
) -> Result<Option<JsonObject>, TestDbError> {
    let text: Option<String> = row.try_get(column)?;
    Ok(text
        .as_deref()
        .map(serde_json::from_str::<JsonObject>)
        .transpose()?)
}

fn decode_policy(row: &tokio_postgres::Row) -> Result<PolicyRow, TestDbError> {
    Ok(PolicyRow {
        policy_id: row.try_get("policy_id")?,
        policy_name: row.try_get("policy_name")?,
        version_number: row.try_get("version_number")?,
        version_status: row.try_get("version_status")?,
        parent_version_id: row.try_get("parent_version_id")?,
        is_latest: row.try_get("is_latest")?,
        published_at: row
            .try_get::<_, Option<NaiveDateTime>>("published_at")?
            .map(NaiveDateTime::and_utc),
        production_at: row
            .try_get::<_, Option<NaiveDateTime>>("production_at")?
            .map(NaiveDateTime::and_utc),
        inherit: row.try_get("inherit")?,
        description: row.try_get("description")?,
        guardrails_add: row.try_get("guardrails_add")?,
        guardrails_remove: row.try_get("guardrails_remove")?,
        condition: decode_json_column(row, "condition")?,
        pipeline: decode_json_column(row, "pipeline")?,
        created_at: row.try_get::<_, NaiveDateTime>("created_at")?.and_utc(),
        updated_at: row.try_get::<_, NaiveDateTime>("updated_at")?.and_utc(),
        created_by: row.try_get("created_by")?,
        updated_by: row.try_get("updated_by")?,
    })
}

fn decode_attachment(row: &tokio_postgres::Row) -> Result<AttachmentRow, TestDbError> {
    Ok(AttachmentRow {
        attachment_id: row.try_get("attachment_id")?,
        policy_name: row.try_get("policy_name")?,
        scope: row.try_get("scope")?,
        teams: row
            .try_get::<_, Option<Vec<String>>>("teams")?
            .unwrap_or_default(),
        keys: row
            .try_get::<_, Option<Vec<String>>>("keys")?
            .unwrap_or_default(),
        models: row
            .try_get::<_, Option<Vec<String>>>("models")?
            .unwrap_or_default(),
        tags: row
            .try_get::<_, Option<Vec<String>>>("tags")?
            .unwrap_or_default(),
        priority: row.try_get("priority")?,
        is_default: row.try_get("is_default")?,
        created_at: row.try_get::<_, NaiveDateTime>("created_at")?.and_utc(),
        updated_at: row.try_get::<_, NaiveDateTime>("updated_at")?.and_utc(),
        created_by: row.try_get("created_by")?,
        updated_by: row.try_get("updated_by")?,
    })
}

pub(crate) struct PgClient {
    pub(crate) pool: Pool,
}

pub(crate) struct PgTable<Row> {
    pool: Pool,
    decode: fn(&tokio_postgres::Row) -> Result<Row, TestDbError>,
    created_at: fn(&Row) -> DateTime<Utc>,
}

trait StoredRow: Serialize + DeserializeOwned + Send + Sync + 'static {
    const TABLE: &'static str;
    const SELECT: &'static str;
    const COLUMNS: &'static [(&'static str, &'static str)];
    const ID_FIELD: &'static str;

    fn decode(row: &tokio_postgres::Row) -> Result<Self, TestDbError>;
    fn created_at(&self) -> DateTime<Utc>;
    fn id(&self) -> &str;
}

impl StoredRow for PolicyRow {
    const TABLE: &'static str = "LiteLLM_PolicyTable";
    const SELECT: &'static str = POLICY_SELECT;
    const COLUMNS: &'static [(&'static str, &'static str)] = POLICY_COLUMNS;
    const ID_FIELD: &'static str = "policy_id";

    fn decode(row: &tokio_postgres::Row) -> Result<Self, TestDbError> {
        decode_policy(row)
    }

    fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    fn id(&self) -> &str {
        &self.policy_id
    }
}

impl StoredRow for AttachmentRow {
    const TABLE: &'static str = "LiteLLM_PolicyAttachmentTable";
    const SELECT: &'static str = ATTACHMENT_SELECT;
    const COLUMNS: &'static [(&'static str, &'static str)] = ATTACHMENT_COLUMNS;
    const ID_FIELD: &'static str = "attachment_id";

    fn decode(row: &tokio_postgres::Row) -> Result<Self, TestDbError> {
        decode_attachment(row)
    }

    fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    fn id(&self) -> &str {
        &self.attachment_id
    }
}

impl PolicyTableSource for PgClient {
    type Table = PgTable<PolicyRow>;

    fn policy_table(&self) -> PgTable<PolicyRow> {
        PgTable {
            pool: self.pool.clone(),
            decode: <PolicyRow as StoredRow>::decode,
            created_at: <PolicyRow as StoredRow>::created_at,
        }
    }
}

impl AttachmentTableSource for PgClient {
    type Table = PgTable<AttachmentRow>;

    fn attachment_table(&self) -> PgTable<AttachmentRow> {
        PgTable {
            pool: self.pool.clone(),
            decode: <AttachmentRow as StoredRow>::decode,
            created_at: <AttachmentRow as StoredRow>::created_at,
        }
    }
}

fn sort_rows<Row>(rows: &mut [Row], order: &PolicyOrder, created_at: fn(&Row) -> DateTime<Utc>) {
    if let Some(sort) = order.get("created_at") {
        rows.sort_by(|left, right| match sort {
            PolicySort::Asc => created_at(left).cmp(&created_at(right)),
            PolicySort::Desc => created_at(right).cmp(&created_at(left)),
        });
    }
}

impl<Row: StoredRow> PolicyTable<Row> for PgTable<Row> {
    type Failure = TestDbError;

    fn create(
        &self,
        mut data: PolicyClause,
    ) -> impl Future<Output = Result<Row, TestDbError>> + Send {
        async move {
            let id = uuid::Uuid::new_v4().to_string();
            data.entry(Row::ID_FIELD.to_owned())
                .or_insert(JsonValue::String(id.clone()));
            pg_insert(&self.pool, Row::TABLE, &data, Row::COLUMNS).await?;
            // Prisma reads back the stored row, so column defaults show up in the answer
            let filter = PolicyClause::from([(Row::ID_FIELD.to_owned(), JsonValue::String(id))]);
            self.find_unique(filter)
                .await?
                .ok_or_else(|| TestDbError::NoRow(Row::TABLE.to_owned()))
        }
    }

    fn find_unique(
        &self,
        filter: PolicyClause,
    ) -> impl Future<Output = Result<Option<Row>, TestDbError>> + Send {
        async move {
            let rows = pg_read(&self.pool, Row::SELECT, self.decode).await?;
            Ok(rows.into_iter().find(|row| row_matches(row, &filter)))
        }
    }

    fn find_many(
        &self,
        filter: Option<PolicyClause>,
        order: Option<PolicyOrder>,
    ) -> impl Future<Output = Result<Vec<Row>, TestDbError>> + Send {
        async move {
            let mut rows = pg_read(&self.pool, Row::SELECT, self.decode).await?;
            if let Some(filter) = &filter {
                rows.retain(|row| row_matches(row, filter));
            }
            if let Some(order) = &order {
                sort_rows(&mut rows, order, self.created_at);
            }
            Ok(rows)
        }
    }

    fn update(
        &self,
        filter: PolicyClause,
        data: PolicyClause,
    ) -> impl Future<Output = Result<Row, TestDbError>> + Send {
        async move {
            let rows = self.find_many(Some(filter.clone()), None).await?;
            let Some(existing) = rows.into_iter().next() else {
                return Err(TestDbError::NoRow(Row::TABLE.to_owned()));
            };
            pg_update(&self.pool, Row::TABLE, &data, &filter, Row::COLUMNS).await?;
            merge_row(&existing, &data)
        }
    }

    // no route here updates or deletes many rows, so no test can observe these two
    #[mutants::skip]
    fn update_many(
        &self,
        filter: PolicyClause,
        data: PolicyClause,
    ) -> impl Future<Output = Result<usize, TestDbError>> + Send {
        async move {
            let rows = self.find_many(Some(filter), None).await?;
            for row in &rows {
                let single = PolicyClause::from([(
                    Row::ID_FIELD.to_owned(),
                    JsonValue::String(row.id().to_owned()),
                )]);
                self.update(single, data.clone()).await?;
            }
            Ok(rows.len())
        }
    }

    fn delete(
        &self,
        filter: PolicyClause,
    ) -> impl Future<Output = Result<Option<Row>, TestDbError>> + Send {
        async move {
            let rows = self.find_many(Some(filter.clone()), None).await?;
            let Some(existing) = rows.into_iter().next() else {
                return Ok(None);
            };
            pg_delete(&self.pool, Row::TABLE, &filter).await?;
            Ok(Some(existing))
        }
    }

    #[mutants::skip]
    fn delete_many(
        &self,
        filter: PolicyClause,
    ) -> impl Future<Output = Result<usize, TestDbError>> + Send {
        async move {
            let rows = self.find_many(Some(filter.clone()), None).await?;
            pg_delete(&self.pool, Row::TABLE, &filter).await?;
            Ok(rows.len())
        }
    }
}

pub(crate) type TestValidator = PolicyValidator<(), NoDatabase, NoRouter>;
pub(crate) type PgState = PolicyCrudState<PgClient, (), NoDatabase, NoRouter>;
pub(crate) type ScopeState = PolicyCrudState<PgClient, (), MissingAliases, MissingModels>;

pub(crate) const fn quiet_validator() -> TestValidator {
    PolicyValidator {
        guardrails: (),
        database: None,
        router: None,
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MissingAliases;

impl AliasDatabase for MissingAliases {
    type Error = Infallible;

    fn team_alias_exists(
        &self,
        _team_alias: &str,
    ) -> impl Future<Output = Result<bool, Infallible>> + Send {
        ready(Ok(false))
    }

    fn key_alias_exists(
        &self,
        _key_alias: &str,
    ) -> impl Future<Output = Result<bool, Infallible>> + Send {
        ready(Ok(false))
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MissingModels;

impl ModelRouter for MissingModels {
    type Error = Infallible;

    fn has_model_name(&self, _model: &str) -> Result<bool, Infallible> {
        Ok(false)
    }

    fn has_pattern_deployments(&self, _model: &str) -> Result<bool, Infallible> {
        Ok(false)
    }
}

pub(crate) fn now() -> DateTime<Utc> {
    Utc::now()
}

pub(crate) fn state<Client, Guardrails, Database, Router>(
    database: Option<Arc<Client>>,
    policies: PolicyRegistry,
    attachments: AttachmentRegistry,
    validator: PolicyValidator<Guardrails, Database, Router>,
) -> PolicyCrudState<Client, Guardrails, Database, Router> {
    PolicyCrudState {
        database,
        policies: Arc::new(Mutex::new(policies)),
        attachments: Arc::new(Mutex::new(attachments)),
        validator,
        now,
    }
}

pub(crate) fn pg_state(
    database: &TestDatabase,
    policies: PolicyRegistry,
    attachments: AttachmentRegistry,
) -> PgState {
    state(
        Some(Arc::new(PgClient {
            pool: database.pool.clone(),
        })),
        policies,
        attachments,
        quiet_validator(),
    )
}

pub(crate) fn pg_state_without_database(
    policies: PolicyRegistry,
    attachments: AttachmentRegistry,
) -> PgState {
    state(None, policies, attachments, quiet_validator())
}

pub(crate) fn scope_state(
    database: &TestDatabase,
    policies: PolicyRegistry,
    attachments: AttachmentRegistry,
) -> ScopeState {
    state(
        Some(Arc::new(PgClient {
            pool: database.pool.clone(),
        })),
        policies,
        attachments,
        PolicyValidator {
            guardrails: (),
            database: Some(MissingAliases),
            router: Some(MissingModels),
        },
    )
}

pub(crate) fn caller(user_id: &str) -> AuthContext {
    let raw = format!(
        r#"{{"principal_type":"human","subject":"{user_id}","user":{{"id":"{user_id}"}},"auth_method":"api_key"}}"#
    );
    let principal: Principal = serde_json::from_str(&raw).expect("a test principal");
    AuthContext { principal }
}

pub(crate) async fn call<Client, Guardrails, Database, Router, Reply>(
    state: PolicyCrudState<Client, Guardrails, Database, Router>,
    mut request: Request<Body>,
    user_id: Option<&str>,
) -> (StatusCode, Reply)
where
    Client: PolicyCrudClient,
    Guardrails: Send + Sync + 'static,
    Database: PolicyCrudDatabase,
    Router: PolicyCrudRouter,
    Reply: DeserializeOwned,
{
    if let Some(user_id) = user_id {
        request.extensions_mut().insert(caller(user_id));
    }
    let response = routes(state)
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let body = serde_json::from_slice(&bytes).expect("the body is JSON");
    (status, body)
}

pub(crate) fn get(uri: &str) -> Request<Body> {
    send(Method::GET, uri, "")
}

pub(crate) fn send(method: Method, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("a valid request")
}

#[derive(Debug, Deserialize)]
pub(crate) struct ErrorDetail {
    pub(crate) detail: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ErrorEnvelope {
    pub(crate) error: ErrorObject,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ErrorObject {
    pub(crate) message: String,
    #[serde(rename = "type")]
    pub(crate) error_type: String,
    pub(crate) code: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ValidationDetail {
    pub(crate) detail: Vec<ValidationIssue>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ValidationIssue {
    #[serde(rename = "type")]
    pub(crate) issue_type: String,
    pub(crate) loc: Vec<LocationPart>,
    pub(crate) msg: String,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum LocationPart {
    Field(String),
    Position(usize),
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResolvedReply {
    pub(crate) policy_id: String,
    pub(crate) policy_name: String,
    pub(crate) resolved_guardrails: Vec<String>,
}

pub(crate) fn config_registry(policies: Vec<(&str, RawPolicy)>) -> PolicyRegistry {
    let mut registry = PolicyRegistry::default();
    let parsed = policies
        .into_iter()
        .map(|(name, raw)| (name.to_owned(), raw))
        .collect::<BTreeMap<_, _>>();
    registry
        .load_policies(parsed)
        .expect("the config policies parse");
    registry
}

pub(crate) fn raw_policy(description: &str, add: &[&str], remove: &[&str]) -> RawPolicy {
    RawPolicy {
        inherit: None,
        description: Some(description.to_owned()),
        guardrails: Some(RawGuardrails::Lists(RawGuardrailLists {
            add: Some(add.iter().map(|name| (*name).to_owned()).collect()),
            remove: Some(remove.iter().map(|name| (*name).to_owned()).collect()),
        })),
        condition: None,
        pipeline: None,
    }
}

pub(crate) fn raw_policy_with_condition_and_pipeline() -> RawPolicy {
    RawPolicy {
        inherit: None,
        description: Some("desc".to_owned()),
        guardrails: None,
        condition: Some(PolicyCondition {
            model: Some(ModelPatterns::One("gpt-4o".to_owned())),
        }),
        pipeline: Some(RawPipeline {
            mode: PipelineMode::PreCall,
            steps: vec![PipelineStep {
                guardrail: "pii".to_owned(),
                on_fail: PipelineAction::Block,
                on_pass: PipelineAction::Next,
                on_error: None,
                pass_data: false,
                modify_response_message: None,
            }],
        }),
    }
}

pub(crate) fn config_attachments(attachments: Vec<PolicyAttachment>) -> AttachmentRegistry {
    let mut registry = AttachmentRegistry::default();
    registry.load_attachments(attachments);
    registry
}

pub(crate) fn config_attachment(policy: &str, teams: Option<Vec<String>>) -> PolicyAttachment {
    PolicyAttachment {
        policy: policy.to_owned(),
        scope: None,
        teams,
        keys: None,
        models: None,
        tags: None,
        priority: Some(7),
        default: true,
    }
}
