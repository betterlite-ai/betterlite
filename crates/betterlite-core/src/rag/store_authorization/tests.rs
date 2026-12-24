#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::payload::PayloadError;
use betterlite_auth::auth_prefetch::permission::lookup::PermissionError;
use betterlite_auth::auth_resource_grants::managed_rows::{
    ManagedRowsQuery, ManagedVectorStoreCache, ManagedVectorStoreRows, VectorStoreRow,
    VectorStoreRowsFailure,
};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::TeamRequest;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::identity_grants::loaders::TeamLoader;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::ui_session_identity::UiSessionTeams;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::content_filter_inputs::DEFAULT_RECURSE_DEPTH;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::managed_resource_rows::files::ManagedVectorStoresTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use betterlite_openai::openai_base_config::Object;
use rstest::rstest;

use crate::api::managed_store_access::error::{ACCESS_DENIED_DETAIL, UNABLE_TO_VALIDATE_DETAIL};
use crate::api::managed_store_access::lookup::{ManagedStoreLookup, ManagedStoreRegistry};
use crate::api::vector_store_access::VectorStoreAccess;
use crate::api::vector_store_access::auth::ObjectPermissionLookup;
use crate::api::vector_store_access::store::ManagedVectorStore;

use super::options::{
    MANAGED_STORE_CALLER_OPTIONS, ProjectionError, ingest_provider_error, merge_ingest_options,
};
use super::{
    AuthorizationError, AuthorizedStores, ScanError, authorize_nested, collect_vector_store_ids,
};

#[test]
fn collects_unique_nested_ids() {
    let payload = serde_json::from_str(
        r#"[{"vector_store_id":"z","child":{"vector_store_id":"z"}},
        [false,3,null,"ignored",{"more":[{"vector_store_id":"a"}]}],
        {"vector_store_ids":["other"],"vector_store_id":" "}]"#,
    )
    .unwrap();
    let ids = collect_vector_store_ids(&payload, DEFAULT_RECURSE_DEPTH).unwrap();
    assert_eq!(ids, BTreeSet::from([" ", "a", "z"]));
    assert!(
        collect_vector_store_ids(&JsonValue::Null, 0)
            .unwrap()
            .is_empty()
    );
}

#[rstest]
#[case::empty(r#""""#)]
#[case::number("42")]
#[case::null("null")]
#[case::bool("false")]
#[case::list("[]")]
#[case::object("{}")]
fn invalid_ids(#[case] input: &str) {
    let payload = serde_json::from_str(&format!(r#"{{"vector_store_id":{input}}}"#)).unwrap();
    let error = collect_vector_store_ids(&payload, 0).unwrap_err();
    assert_eq!(error, ScanError::InvalidId);
    assert_eq!(ScanError::STATUS, 400);
    assert_eq!(
        error.to_string(),
        "vector_store_id must be a non-empty string"
    );
}

#[test]
fn depth_boundary() {
    let bottom = serde_json::from_str::<JsonValue>(r#"{"vector_store_id":"bottom"}"#).unwrap();
    let payload = (0..100_u32).fold(bottom, |child, _level| JsonValue::Array(vec![child]));
    assert_eq!(
        collect_vector_store_ids(&payload, DEFAULT_RECURSE_DEPTH).unwrap(),
        BTreeSet::from(["bottom"])
    );
    let deeper = JsonValue::Array(vec![payload]);
    let error = collect_vector_store_ids(&deeper, DEFAULT_RECURSE_DEPTH).unwrap_err();
    assert_eq!(error, ScanError::Depth { limit: 100 });
    assert_eq!(
        error.to_string(),
        "Max depth of 100 exceeded while scanning vector_store_id values"
    );
}

#[test]
fn configured_depth() {
    let lookup = BTreeMap::from([(String::from("DEFAULT_MAX_RECURSE_DEPTH"), String::from("1"))]);
    let limit = ConfigLoader { lookup }
        .load("")
        .unwrap()
        .sections
        .content_filter_inputs
        .max_recurse_depth;
    let payload = serde_json::from_str(r#"{"one":[{}]}"#).unwrap();
    assert_eq!(
        collect_vector_store_ids(&payload, limit),
        Err(ScanError::Depth { limit: 1 })
    );
    assert_eq!(
        collect_vector_store_ids(&JsonValue::Null, -1),
        Err(ScanError::Depth { limit: -1 })
    );
}

#[test]
fn flat_list_beyond_limit() {
    let payload =
        serde_json::from_str(r#"{"vector_store_id":"ok","empty":[],"data":[false,null,"a",3]}"#)
            .unwrap();
    assert_eq!(
        collect_vector_store_ids(&payload, 0).unwrap(),
        BTreeSet::from(["ok"])
    );
}

#[test]
fn nested_list_beyond_limit() {
    let nested = serde_json::from_str(r#"{"data":[0,[]]}"#).unwrap();
    let object = serde_json::from_str("[[1,{}]]").unwrap();
    let error = Err(ScanError::Depth { limit: 0 });
    assert_eq!(collect_vector_store_ids(&nested, 0), error);
    assert_eq!(collect_vector_store_ids(&object, 0), error);
}

#[test]
fn checks_siblings_last_in_first() {
    let invalid_last = serde_json::from_str(r#"[{"child":{}},{"vector_store_id":""}]"#).unwrap();
    let deep_last = serde_json::from_str(r#"[{"vector_store_id":""},{"child":{}}]"#).unwrap();
    assert_eq!(
        collect_vector_store_ids(&invalid_last, 1),
        Err(ScanError::InvalidId)
    );
    assert_eq!(
        collect_vector_store_ids(&deep_last, 1),
        Err(ScanError::Depth { limit: 1 })
    );
}

#[test]
fn types_allowlist() {
    assert_eq!(
        MANAGED_STORE_CALLER_OPTIONS,
        [
            "vector_store_id",
            "data_source_id",
            "wait_for_ingestion",
            "ingestion_timeout",
            "custom_metadata",
            "file_description",
            "max_embedding_requests_per_min",
        ]
    );
}

#[test]
fn unmanaged_keeps_all_options() {
    let caller = serde_json::from_str(
        r#"{"vector_store_id":"native","custom_llm_provider":"gemini","extra":[1],"blank":null}"#,
    )
    .unwrap();
    let merged = merge_ingest_options(&caller, None, |_store| panic!("no registration")).unwrap();
    assert_eq!(merged.as_ref(), &caller);
    assert_eq!(ingest_provider_error(merged.as_ref()), None);
}

#[test]
fn managed_filters_and_overrides() {
    let caller = serde_json::from_str(
        r#"{
        "vector_store_id":"vs","custom_llm_provider":"bad","region":"caller","extra":false,
        "data_source_id":"source","wait_for_ingestion":false,"ingestion_timeout":0,
        "custom_metadata":{"x":1},"file_description":"","max_embedding_requests_per_min":5
    }"#,
    )
    .unwrap();
    let store = serde_json::from_str(
        r#"{"vector_store_id":"vs","litellm_params":{
        "custom_llm_provider":"bedrock","ingestion_timeout":10,"region":null,"empty":"",
        "aws_region_name":"eu","other":null,"file_description":null,"zero":0,"flag":false}}"#,
    )
    .unwrap();
    let merged = merge_ingest_options(&caller, Some(&store), |record| {
        serde_json::from_value(record.0.litellm_params.clone().unwrap())
    })
    .unwrap();
    let expected: Object = serde_json::from_str(
        r#"{
        "vector_store_id":"vs","data_source_id":"source","wait_for_ingestion":false,
        "ingestion_timeout":10,"custom_metadata":{"x":1},"file_description":"",
        "max_embedding_requests_per_min":5,"custom_llm_provider":"bedrock",
        "aws_region_name":"eu","empty":"","zero":0,"flag":false
    }"#,
    )
    .unwrap();
    assert_eq!(merged.as_ref(), &expected);
    assert_eq!(ingest_provider_error(merged.as_ref()), None);
}

#[test]
fn projection_failure_stops_merge() {
    let result = merge_ingest_options(
        &Object::new(),
        Some(&ManagedVectorStore::default()),
        |_store| serde_json::from_str("null"),
    );
    assert!(matches!(result, Err(ProjectionError::Registration(_))));
}

#[test]
fn provider_validation() {
    assert_eq!(ingest_provider_error(&Object::new()), None);
    let mut config = Object::new();
    config.insert("custom_llm_provider".to_owned(), JsonValue::Null);
    assert_eq!(
        ingest_provider_error(&config).as_deref(),
        Some("custom_llm_provider must be a string")
    );
    config.insert("custom_llm_provider".to_owned(), JsonValue::from("alien"));
    assert_eq!(
        ingest_provider_error(&config).as_deref(),
        Some(
            "Provider 'alien' is not supported for RAG ingestion. Supported providers: openai, bedrock, gemini, s3_vectors, vertex_ai"
        )
    );
}

#[derive(Default)]
struct Registry {
    calls: Mutex<Vec<String>>,
}

impl ManagedStoreRegistry for Registry {
    type Error = io::Error;

    fn lookup(
        &self,
        vector_store_id: &str,
    ) -> Result<Option<LiteLlmManagedVectorStore>, io::Error> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(vector_store_id.to_owned());
        match vector_store_id {
            "missing" => Ok(None),
            "offline" => Err(io::Error::other("offline")),
            _ => {
                let team = if vector_store_id == "denied" {
                    "other"
                } else {
                    "owner"
                };
                let record = format!(
                    r#"{{"vector_store_id":"{vector_store_id}","team_id":"{team}","litellm_params":"{{\"region\":\"east\"}}"}}"#
                );
                Ok(Some(serde_json::from_str(&record)?))
            }
        }
    }
}

#[async_trait]
impl ObjectPermissionLookup for Registry {
    fn has_database(&self) -> bool {
        false
    }

    async fn load_permission(
        &self,
        _object_permission_id: &str,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, PermissionError> {
        panic!("no permission rows")
    }
}

#[async_trait]
impl TeamLoader for Registry {
    async fn load_team(
        &self,
        _request: TeamRequest<'_>,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        panic!("no team lookup")
    }
}

#[async_trait]
impl UiSessionTeams for Registry {
    fn has_database(&self) -> bool {
        false
    }

    async fn user_teams(
        &self,
        _user_id: &str,
        _fresh: bool,
    ) -> Result<Option<Vec<String>>, UserLookupError> {
        panic!("not a UI session")
    }
}

#[async_trait]
impl ManagedVectorStoreRows for Registry {
    async fn by_uuids(
        &self,
        _query: ManagedRowsQuery,
    ) -> Result<Vec<VectorStoreRow>, VectorStoreRowsFailure> {
        panic!("no database")
    }
}

#[async_trait]
impl ManagedVectorStoreCache for Registry {
    fn management_ttl(&self) -> f64 {
        panic!("no TTL lookup")
    }

    async fn read(&self, _key: &str) -> Result<Option<ManagedVectorStoresTable>, PayloadError> {
        panic!("no cache read")
    }

    async fn write(
        &self,
        _key: &str,
        _row: &ManagedVectorStoresTable,
        _ttl: f64,
    ) -> Result<(), AuthCacheError> {
        panic!("no cache write")
    }
}

impl Registry {
    async fn authorize(
        &self,
        text: &str,
    ) -> Result<AuthorizedStores, AuthorizationError<io::Error>> {
        let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
            "team_id".to_owned(),
            JsonData::String("owner".to_owned()),
        )])))
        .unwrap();
        let access = VectorStoreAccess {
            permissions: self,
            teams: self,
            session_teams: self,
        };
        let lookup = ManagedStoreLookup {
            registry: Some(self),
            database: false,
            rows: self,
            cache: self,
        };
        let payload = serde_json::from_str(text).unwrap();
        authorize_nested(&payload, DEFAULT_RECURSE_DEPTH, &lookup, &access, &auth).await
    }
}

#[tokio::test]
async fn sorted_authorization() {
    let registry = Registry::default();
    let payload = r#"{
        "vector_store_id":"z",
        "nested":[{"vector_store_id":"a"},{"vector_store_id":"missing"},{"vector_store_id":"a"}]
    }"#;
    let result = Box::pin(registry.authorize(payload)).await.unwrap();
    assert_eq!(*registry.calls.lock().unwrap(), ["a", "missing", "z"]);
    let stores: &BTreeMap<String, ManagedVectorStore> = result.as_ref();
    assert_eq!(stores.keys().collect::<Vec<_>>(), ["a", "z"]);
    let record = &stores["z"].0;
    assert_eq!(record.vector_store_id.as_deref(), Some("z"));
    assert_eq!(record.litellm_params.as_ref().unwrap()["region"], "east");
}

#[tokio::test]
async fn validates_before_lookup() {
    let registry = Registry::default();
    let payload = r#"{"vector_store_id":"a","nested":{"vector_store_id":null}}"#;
    let error = Box::pin(registry.authorize(payload)).await.unwrap_err();
    assert_eq!(error.status(), 400);
    assert_eq!(
        error.detail()["error"],
        "vector_store_id must be a non-empty string"
    );
    assert!(matches!(
        error,
        AuthorizationError::Scan(ScanError::InvalidId)
    ));
    assert!(registry.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn denial_aborts_authorization() {
    let registry = Registry::default();
    let payload =
        r#"[{"vector_store_id":"z"},{"vector_store_id":"denied"},{"vector_store_id":"a"}]"#;
    let error = Box::pin(registry.authorize(payload)).await.unwrap_err();
    assert_eq!(*registry.calls.lock().unwrap(), ["a", "denied"]);
    assert_eq!(error.status(), 403);
    assert_eq!(error.detail(), ACCESS_DENIED_DETAIL);
    let AuthorizationError::Access(source) = error else {
        panic!("expected a denial")
    };
    assert_eq!(source.detail(), ACCESS_DENIED_DETAIL);
}

#[tokio::test]
async fn registry_failure_is_closed() {
    let registry = Registry::default();
    let payload = r#"{"vector_store_id":"offline"}"#;
    let error = Box::pin(registry.authorize(payload)).await.unwrap_err();
    assert_eq!(error.status(), 500);
    assert_eq!(error.detail(), UNABLE_TO_VALIDATE_DETAIL);
    let AuthorizationError::Access(source) = error else {
        panic!("expected a lookup failure")
    };
    assert_eq!(source.detail(), UNABLE_TO_VALIDATE_DETAIL);
}
