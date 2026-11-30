use std::collections::BTreeMap;
use std::path::PathBuf;

use betterlite_cache::types::cache_type::{CacheMode, LiteLlmCacheType};
use betterlite_cache::types::call_type::{CachingSupportedCallType, SUPPORTED_CALL_TYPES};
use betterlite_cache::types::semantic::SemanticCacheScope;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use serde::Deserialize;
use serde::de::IntoDeserializer as _;

use super::super::error::CacheParamError;
use crate::cache_settings_update::manager::CacheParams;

const DEFAULT_REDIS_TTL_OPTION: &str = "default_redis_ttl";
const STARTUP_NODES_OPTION: &str = "startup_nodes";
const REDIS_STARTUP_NODES_OPTION: &str = "redis_startup_nodes";
const URL_OPTION: &str = "url";

// Cache.__init__ binds these by name before its **kwargs reach RedisCache and redis-py; default_redis_ttl is litellm's own global rather than a Cache kwarg
const CACHE_ONLY_OPTIONS: &str = "type mode namespace ttl default_in_memory_ttl default_in_redis_ttl \
    default_redis_ttl similarity_threshold supported_call_types azure_account_url azure_blob_container \
    s3_bucket_name s3_region_name s3_api_version s3_use_ssl s3_verify s3_endpoint_url \
    s3_aws_access_key_id s3_aws_secret_access_key s3_aws_session_token s3_config s3_path \
    gcs_bucket_name gcs_path_service_account gcs_path redis_semantic_cache_embedding_model \
    redis_semantic_cache_index_name valkey_semantic_cache_embedding_model \
    valkey_semantic_cache_index_name redis_flush_size disk_cache_dir qdrant_api_base \
    qdrant_api_key qdrant_collection_name qdrant_quantization_config \
    qdrant_semantic_cache_embedding_model qdrant_semantic_cache_vector_size \
    semantic_cache_embedding_max_input_tokens semantic_cache_embedding_timeout semantic_cache_scope \
    gcp_service_account gcp_ssl_ca_certs _backend";

// The Cache(**kwargs) named parameters, read with LiteLLM's defaults; serde_path_to_error names the option a value breaks
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawParams {
    #[serde(rename = "type")]
    cache_type: Option<LiteLlmCacheType>,
    mode: Option<CacheMode>,
    namespace: Option<String>,
    ttl: Option<f64>,
    default_in_memory_ttl: Option<f64>,
    default_in_redis_ttl: Option<f64>,
    default_redis_ttl: Option<f64>,
    supported_call_types: Option<Vec<CachingSupportedCallType>>,
    semantic_cache_scope: Option<SemanticCacheScope>,
    redis_flush_size: Option<usize>,
    disk_cache_dir: Option<PathBuf>,
}

// A stored cache row split into the Cache settings B4299 opens and the Redis options a plain Redis backend passes through
pub(crate) struct ParsedParams {
    pub(crate) cache_type: LiteLlmCacheType,
    pub(crate) mode: CacheMode,
    pub(crate) namespace: Option<String>,
    pub(crate) ttl: Option<f64>,
    pub(crate) default_in_memory_ttl: Option<f64>,
    pub(crate) default_in_redis_ttl: Option<f64>,
    pub(crate) supported_call_types: Vec<CachingSupportedCallType>,
    pub(crate) semantic_cache_scope: SemanticCacheScope,
    pub(crate) redis_flush_size: Option<usize>,
    pub(crate) disk_cache_dir: Option<PathBuf>,
    pub(crate) redis: RedisOverrides,
}

pub(crate) fn parse(params: &CacheParams) -> Result<ParsedParams, CacheParamError> {
    let object: BTreeMap<String, JsonValue> = params
        .iter()
        .map(|(key, value)| (key.clone(), param_json(value)))
        .collect();
    let raw: RawParams = serde_path_to_error::deserialize(object.clone().into_deserializer())
        .map_err(|source| CacheParamError::Option { source })?;
    let cache_type = raw.cache_type.unwrap_or(LiteLlmCacheType::Local);
    let redis = match cache_type {
        LiteLlmCacheType::Redis => {
            redis_overrides(object).map_err(|source| CacheParamError::Option { source })?
        }
        LiteLlmCacheType::Local
        | LiteLlmCacheType::RedisSemantic
        | LiteLlmCacheType::ValkeySemantic
        | LiteLlmCacheType::S3
        | LiteLlmCacheType::Disk
        | LiteLlmCacheType::QdrantSemantic
        | LiteLlmCacheType::AzureBlob
        | LiteLlmCacheType::Gcs => RedisOverrides::default(),
    };
    Ok(ParsedParams {
        cache_type,
        mode: raw.mode.unwrap_or(CacheMode::DefaultOn),
        namespace: raw.namespace,
        ttl: raw.ttl,
        default_in_memory_ttl: raw.default_in_memory_ttl,
        default_in_redis_ttl: raw.default_in_redis_ttl,
        supported_call_types: raw
            .supported_call_types
            .unwrap_or_else(|| SUPPORTED_CALL_TYPES.to_vec()),
        semantic_cache_scope: raw.semantic_cache_scope.unwrap_or(SemanticCacheScope::Key),
        redis_flush_size: raw.redis_flush_size,
        disk_cache_dir: raw.disk_cache_dir,
        redis,
    })
}

fn param_json(value: &Json) -> JsonValue {
    match value {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::String(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(param_json).collect()),
        Json::Object(entries) => JsonValue::Object(
            entries
                .iter()
                .map(|(key, entry)| (key.clone(), param_json(entry)))
                .collect(),
        ),
    }
}

// _init_cache assigns litellm.default_redis_ttl from the raw row before Cache(**cache_params) runs, so an explicit null clears it
pub(crate) enum RedisTtlUpdate {
    Absent,
    Cleared,
    Set(f64),
}

pub(crate) fn redis_ttl_update(params: &CacheParams) -> Result<RedisTtlUpdate, CacheParamError> {
    let Some(value) = params.get(DEFAULT_REDIS_TTL_OPTION) else {
        return Ok(RedisTtlUpdate::Absent);
    };
    let object = BTreeMap::from([(DEFAULT_REDIS_TTL_OPTION.to_owned(), param_json(value))]);
    let raw: RawParams = serde_path_to_error::deserialize(object.into_deserializer())
        .map_err(|source| CacheParamError::Option { source })?;
    Ok(match raw.default_redis_ttl {
        Some(seconds) => RedisTtlUpdate::Set(seconds),
        None => RedisTtlUpdate::Cleared,
    })
}

// Cache.__init__ binds its own names and hands the rest to RedisCache, so the stored row and the connection test split the map here
pub(crate) fn redis_overrides(
    mut object: BTreeMap<String, JsonValue>,
) -> Result<RedisOverrides, serde_path_to_error::Error<serde_json::Error>> {
    let explicit_null_url = object.get(URL_OPTION).is_some_and(JsonValue::is_null);
    if let Some(startup_nodes) = object.remove(REDIS_STARTUP_NODES_OPTION) {
        object.insert(STARTUP_NODES_OPTION.to_owned(), startup_nodes);
    }
    object.retain(|name, _value| !CACHE_ONLY_OPTIONS.split(' ').any(|known| known == name));
    // redis-py treats a null kwarg as unset, while the passthrough map has no null: only an explicit url null carries meaning
    object.retain(|_name, value| !value.is_null());
    if explicit_null_url {
        object.insert(URL_OPTION.to_owned(), JsonValue::Null);
    }
    serde_path_to_error::deserialize(object.into_deserializer())
}
