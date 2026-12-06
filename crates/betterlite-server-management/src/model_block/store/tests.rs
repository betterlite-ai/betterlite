#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::{JsonData, Timestamp};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::Payload;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::resource_rows::model::{ModelFields, ProxyModelTable};
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use chrono::{FixedOffset, NaiveDate, TimeZone as _, Utc};

use super::{ModelBlockStore as _, RepositoryStore, StoreError, row_object};

fn model_repository(client: Option<PrismaClient<'_>>) -> ModelRepository<'_> {
    ModelRepository::new(
        client,
        redis_config_change_publisher::<TableError>(None),
        None,
        DbCipher {
            settings: CipherSettings {
                signing_key: None,
                algorithm: Algorithm::XSalsa20Poly1305,
            },
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        },
    )
}

const fn client<'db>(
    writer: &'db PostgresStore,
    reader: &'db PostgresStore,
    availability: &'db Availability,
) -> PrismaClient<'db> {
    PrismaClient {
        writer,
        reader,
        availability,
    }
}

fn row_with(
    litellm_params: Payload,
    model_info: Option<Payload>,
    created_at: Option<Timestamp>,
    updated_at: Option<Timestamp>,
) -> ProxyModelTable {
    ProxyModelTable {
        fields: ModelFields {
            model_id: "m1".to_owned(),
            model_name: "gpt".to_owned(),
            litellm_params,
            model_info,
            blocked: true,
            created_at,
            created_by: Some("creator".to_owned()),
            updated_at,
            updated_by: Some("admin-user".to_owned()),
        },
    }
}

#[test]
fn connected_requires_a_database_client() {
    let absent = model_repository(None);
    assert!(!RepositoryStore::from(&absent).connected());
    let store = PostgresStore { pool: None };
    let availability = Availability::default();
    let present = model_repository(Some(client(&store, &store, &availability)));
    assert!(RepositoryStore::from(&present).connected());
}

// A repository with a client but no pool: the SQL read fails before any row comes back.
#[tokio::test]
async fn a_read_without_a_connection_is_a_store_error() {
    let store = PostgresStore { pool: None };
    let availability = Availability::default();
    let models = model_repository(Some(client(&store, &store, &availability)));
    let rows = RepositoryStore::from(&models);
    match rows.find_row("m1").await {
        Err(StoreError::Table(_)) => {}
        other => panic!("expected a table store error, found {other:?}"),
    }
}

#[tokio::test]
async fn a_write_without_a_connection_is_a_store_error() {
    let store = PostgresStore { pool: None };
    let availability = Availability::default();
    let models = model_repository(Some(client(&store, &store, &availability)));
    let rows = RepositoryStore::from(&models);
    match rows
        .update_blocked("m1", true, "admin-user", "2024-01-02T03:04:05")
        .await
    {
        Err(StoreError::Table(_)) => {}
        other => panic!("expected a table store error, found {other:?}"),
    }
}

#[test]
fn row_object_renders_the_text_columns() {
    let object = row_object(row_with(Payload(BTreeMap::new()), None, None, None));

    assert_eq!(object.get("model_id"), Some(&Json::Text("m1".to_owned())));
    assert_eq!(
        object.get("model_name"),
        Some(&Json::Text("gpt".to_owned()))
    );
    assert_eq!(object.get("blocked"), Some(&Json::Bool(true)));
    assert_eq!(
        object.get("created_by"),
        Some(&Json::Text("creator".to_owned()))
    );
    assert_eq!(
        object.get("updated_by"),
        Some(&Json::Text("admin-user".to_owned()))
    );
    // LiteLLM's pydantic row keeps the nullable columns in the dump, as JSON null.
    assert_eq!(object.get("model_info"), Some(&Json::Null));
    assert_eq!(object.get("created_at"), Some(&Json::Null));
    assert_eq!(object.get("updated_at"), Some(&Json::Null));
}

#[test]
fn row_object_renders_the_json_columns() {
    let params = BTreeMap::from([
        ("api_base".to_owned(), JsonData::Null),
        ("drop_params".to_owned(), JsonData::Bool(true)),
        (
            "model".to_owned(),
            JsonData::String("openai/gpt-4o".to_owned()),
        ),
        (
            "tags".to_owned(),
            JsonData::Array(vec![JsonData::String("chat".to_owned())]),
        ),
    ]);
    let info = BTreeMap::from([("db_model".to_owned(), JsonData::Bool(true))]);
    let object = row_object(row_with(Payload(params), Some(Payload(info)), None, None));

    let mut expected_params = JsonObject::new();
    expected_params.insert("api_base".to_owned(), Json::Null);
    expected_params.insert("drop_params".to_owned(), Json::Bool(true));
    expected_params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    expected_params.insert(
        "tags".to_owned(),
        Json::List(vec![Json::Text("chat".to_owned())]),
    );
    assert_eq!(
        object.get("litellm_params"),
        Some(&Json::Object(expected_params))
    );
    let mut expected_info = JsonObject::new();
    expected_info.insert("db_model".to_owned(), Json::Bool(true));
    assert_eq!(object.get("model_info"), Some(&Json::Object(expected_info)));
}

#[test]
fn row_object_renders_python_timestamps() {
    let created_at = NaiveDate::from_ymd_opt(2024, 1, 2)
        .unwrap()
        .and_hms_milli_opt(3, 4, 5, 600)
        .unwrap();
    let updated_at = FixedOffset::east_opt(3600)
        .unwrap()
        .with_ymd_and_hms(2024, 6, 7, 8, 9, 10)
        .unwrap();
    let object = row_object(row_with(
        Payload(BTreeMap::new()),
        None,
        Some(Timestamp::Naive(created_at)),
        Some(Timestamp::Aware(updated_at)),
    ));

    assert_eq!(
        object.get("created_at"),
        Some(&Json::Text("2024-01-02T03:04:05.600000".to_owned()))
    );
    assert_eq!(
        object.get("updated_at"),
        Some(&Json::Text("2024-06-07T08:09:10+01:00".to_owned()))
    );
}

// FastAPI's isoformat prints an aware UTC value with +00:00; only the audit record's stored text uses Z.
#[test]
fn row_object_renders_utc_timestamps_with_the_python_offset() {
    let utc = Utc
        .with_ymd_and_hms(2024, 6, 7, 8, 9, 10)
        .unwrap()
        .fixed_offset();
    let object = row_object(row_with(
        Payload(BTreeMap::new()),
        None,
        Some(Timestamp::Aware(utc)),
        None,
    ));

    assert_eq!(
        object.get("created_at"),
        Some(&Json::Text("2024-06-07T08:09:10+00:00".to_owned()))
    );
}
