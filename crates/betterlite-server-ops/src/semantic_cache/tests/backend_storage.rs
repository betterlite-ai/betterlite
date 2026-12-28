use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_cache::backend::CacheBackend as _;
use betterlite_cache::cache_key::value::KeyValue;
use betterlite_cache::envelope::backend;
use betterlite_cache::envelope::lookup::CacheLookup;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::redis_semantic_cache::index::SemanticIndex;
use betterlite_prompts::redis_semantic_cache::live::{SharedIndexConnector, redis_origin};
use betterlite_prompts::redis_semantic_cache::{error::RedisSemanticError, ports as redis};
use betterlite_prompts::valkey_semantic_cache::{error::ValkeySemanticError, ports as valkey};
use rstest::rstest;
use sha2::{Digest as _, Sha256};
use url::Url;

use super::super::backend::index::IndexError;
use super::super::build::Options;
use super::{REDIS, SemanticBackend, VALKEY, build, deps, exercise};

const INDEX: &str = "litellm_semantic_cache_index";

#[derive(Default)]
struct Index {
    info: Option<Json>,
    prompts: Mutex<Vec<String>>,
    stored: Mutex<BTreeMap<String, (String, Option<i64>)>>,
}

#[async_trait]
impl redis::SemanticEmbedder for Index {
    async fn embed(
        &self,
        prompt: &str,
        metadata: Option<&Object>,
    ) -> Result<Vec<f32>, redis::SemanticEmbedError> {
        let tenant = metadata.unwrap()["tenant"].as_str().unwrap();
        self.prompts
            .lock()
            .unwrap()
            .push(format!("{tenant}/{prompt}"));
        Ok(vec![0.5_f32])
    }
}

#[async_trait]
impl redis::SemanticRedisIndex for Index {
    async fn ft_info(&self, index: &str) -> Result<Option<Json>, RedisSemanticError> {
        assert_eq!(index, INDEX);
        Ok(self.info.clone())
    }
    async fn ft_create(&self, _: &redis::IndexSchema) -> Result<(), RedisSemanticError> {
        panic!("unexpected create")
    }
    async fn ft_dropindex(&self, _: &str) -> Result<(), RedisSemanticError> {
        panic!("unexpected drop")
    }
    async fn ft_search(
        &self,
        index: &str,
        query: &redis::SemanticSearchQuery,
    ) -> Result<Vec<redis::Hit>, RedisSemanticError> {
        assert_eq!(index, INDEX);
        assert_eq!(query.cache_key, "key");
        assert_eq!(query.vector, [0.5_f32]);
        Ok(vec![redis::Hit {
            prompt: Some("read me".to_owned()),
            response: Some("42".to_owned()),
            litellm_cache_key: Some("key".to_owned()),
            vector_distance: Some(0.0_f64),
        }])
    }

    async fn store_hash(
        &self,
        key: &str,
        fields: &redis::CacheEntryFields,
        ttl: Option<i64>,
    ) -> Result<(), RedisSemanticError> {
        assert_eq!(fields.prompt, "read me");
        let raw = format!("read melitellm_cache_key{}", fields.litellm_cache_key);
        assert_eq!(key, format!("{INDEX}:{}", hex::encode(Sha256::digest(raw))));
        self.stored.lock().unwrap().insert(
            fields.litellm_cache_key.clone(),
            (fields.response.clone(), ttl),
        );
        Ok(())
    }
}

#[async_trait]
impl valkey::ValkeyIndex for Index {
    async fn ft_create(
        &self,
        index: &str,
        schema: &valkey::IndexSchema,
    ) -> Result<(), ValkeySemanticError> {
        assert_eq!(index, INDEX);
        assert_eq!(schema.dimension, 1);
        Ok(())
    }
    async fn ft_info(&self, index: &str) -> Result<Json, ValkeySemanticError> {
        assert_eq!(index, INDEX);
        self.info
            .clone()
            .ok_or(ValkeySemanticError::MalformedIndexInfo)
    }
    async fn ft_search(
        &self,
        index: &str,
        query: &valkey::KnnQuery,
        vector: &[u8],
    ) -> Result<Vec<valkey::Hit>, ValkeySemanticError> {
        assert_eq!(index, INDEX);
        assert_eq!(vector, 0.5_f32.to_le_bytes());
        let scope = hex::encode(Sha256::digest("key"));
        assert!(
            query
                .text
                .contains(&format!("@litellm_cache_key:{{{scope}}}"))
        );
        Ok(vec![valkey::Hit {
            response: "42".to_owned(),
            distance: 0.0_f64,
        }])
    }

    async fn store_hash(
        &self,
        key: &str,
        fields: &valkey::DocMapping,
        ttl: Option<i64>,
    ) -> Result<(), ValkeySemanticError> {
        let prefix = format!("{INDEX}:{}:", fields.litellm_cache_key);
        assert!(key.starts_with(&prefix));
        assert_eq!(fields.prompt, "read me");
        let entry = (fields.response.clone(), ttl);
        let mut stored = self.stored.lock().unwrap();
        assert!(
            stored
                .insert(fields.litellm_cache_key.clone(), entry)
                .is_none()
        );
        Ok(())
    }
}

fn recording(text: &str, index: &Arc<Index>) -> SemanticBackend {
    let mut backend = build(text, &deps(&[]));
    match &mut backend {
        SemanticBackend::Redis(cache, _) => {
            let client = Arc::get_mut(cache).unwrap();
            client.embedder = Arc::<Index>::clone(index);
            let semantic = SemanticIndex {
                backend: Arc::<Index>::clone(index),
                name: INDEX.to_owned(),
                dimension: 1,
            };
            client
                .index
                .set(semantic)
                .unwrap_or_else(|_error| panic!("index was initialized twice"));
        }
        SemanticBackend::Valkey(cache, _) => {
            let client = Arc::get_mut(cache).unwrap();
            client.embedder = Arc::<Index>::clone(index);
            client.index = Some(Arc::<Index>::clone(index));
        }
        SemanticBackend::Qdrant(_, _) => panic!("expected Redis or Valkey"),
    }
    backend
}

#[rstest]
#[case::redis(REDIS, r#"["index_name","books","num_docs",7]"#)]
#[case::valkey(VALKEY, r#"{"index_name":"books","num_docs":7}"#)]
#[tokio::test]
async fn readiness_returns_index_details(#[case] text: &str, #[case] response: &str) {
    let index = Arc::new(Index {
        info: Some(serde_json::from_str(response).unwrap()),
        prompts: Mutex::default(),
        stored: Mutex::default(),
    });
    let backend = recording(text, &index);
    let expected: Json = serde_json::from_str(r#"{"index_name":"books","num_docs":7}"#).unwrap();
    assert_eq!(backend.index_info().await, Some(Ok(expected)));
    assert!(index.prompts.lock().unwrap().is_empty());
}

#[rstest]
#[case::redis(REDIS)]
#[case::valkey(VALKEY)]
#[tokio::test]
async fn readiness_keeps_probe_cause(#[case] text: &str) {
    let backend = recording(text, &Arc::new(Index::default()));
    let cause = backend.probe_index().await.unwrap_err();
    let message = cause.to_string();
    if text == REDIS {
        let IndexError::Redis(RedisSemanticError::MissingIndex { index }) = cause else {
            panic!("expected the missing Redis index")
        };
        assert_eq!(index, INDEX);
    } else {
        assert!(matches!(
            cause,
            IndexError::Valkey(ValkeySemanticError::MalformedIndexInfo)
        ));
    }
    assert_eq!(backend.index_info().await, Some(Err(message)));
}

#[rstest]
#[case::redis(REDIS)]
#[case::valkey(VALKEY)]
#[tokio::test]
async fn forwards_scoped_operations(#[case] text: &str) {
    let index = Arc::new(Index::default());
    let backend = recording(text, &index);
    assert_eq!(exercise(&backend).await, Some(CacheValue::Integer(42)));
    let expected = [
        ("key", "true", Some(8)),
        ("a", "3", Some(8)),
        ("b", "null", Some(8)),
        ("batch", "42", None),
        ("request", "null", None),
        ("batch-request", "null", None),
    ]
    .map(|(key, value, ttl)| {
        let scope = if text == REDIS {
            key.to_owned()
        } else {
            hex::encode(Sha256::digest(key))
        };
        (scope, (value.to_owned(), ttl))
    });
    assert_eq!(*index.stored.lock().unwrap(), BTreeMap::from(expected));
    assert_eq!(*index.prompts.lock().unwrap(), ["t/read me"; 8]);
}

#[rstest]
#[case::redis(REDIS)]
#[case::valkey(VALKEY)]
#[tokio::test]
async fn reads_only_projected_inputs(#[case] text: &str) {
    let index = Arc::new(Index::default());
    let kwargs =
        serde_json::from_str(r#"{"input":["one","two"],"metadata":{"tenant":"batch"}}"#).unwrap();
    let bound = recording(text, &index).bind(&kwargs).unwrap();
    let bridge: &dyn backend::EnvelopeBackend = &bound;
    let mut lookup = CacheLookup::default();
    assert_eq!(
        bridge.async_get_cache("key", &mut lookup).await.unwrap(),
        None
    );
    assert!(index.prompts.lock().unwrap().is_empty());
    lookup.input = Some(KeyValue::String("item".to_owned()));
    lookup.metadata = Some(serde_json::from_str(r#"{"tenant":"read"}"#).unwrap());
    assert_eq!(
        bridge.async_get_cache("key", &mut lookup).await.unwrap(),
        Some(CacheValue::Integer(42))
    );
    assert_eq!(*index.prompts.lock().unwrap(), ["read/item"]);
}

#[rstest]
#[case::overflow(REDIS, 1.0e20_f64)]
#[case::nonfinite(REDIS, f64::NAN)]
#[tokio::test]
async fn rejects_unrepresentable_ttl(#[case] text: &str, #[case] seconds: f64) {
    let index = Arc::new(Index::default());
    let kwargs = serde_json::from_str(r#"{"input":"read me","metadata":{"tenant":"t"}}"#).unwrap();
    let bound = recording(text, &index).bind(&kwargs).unwrap();
    let error = bound
        .async_set_cache("key", CacheValue::Null, Some(seconds))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("ttl"));
    let entries = vec![("a".to_owned(), CacheValue::Integer(3))];
    let pipeline = bound
        .async_set_cache_pipeline(entries, Some(seconds))
        .await
        .unwrap_err();
    assert_eq!(pipeline.to_string(), error.to_string());
    assert!(index.stored.lock().unwrap().is_empty());
}

#[test]
fn build_redis_target_excludes_userinfo_and_database() {
    let url = Url::parse("rediss://user:private@cache/3?token=other").unwrap();
    let target = redis_origin(&url).unwrap();
    assert_eq!(target.ascii_serialization(), "rediss://cache:6379");
    assert!(!format!("{target:?}").contains("private"));
    let alternate = Url::parse("redis://cache:6379").unwrap();
    assert_ne!(target, redis_origin(&alternate).unwrap());
}

#[rstest]
#[case::dns("cache.example", "cache.example")]
#[case::ipv6("2001:db8::1", "[2001:db8::1]")]
fn build_redis_tls_target_requires_the_matching_rediss_url(
    #[case] host: &str,
    #[case] authority: &str,
) {
    let deps = deps(&[
        ("REDIS_HOST", host),
        ("REDIS_PORT", "6380"),
        ("REDIS_SSL", "true"),
    ]);
    let params = serde_json::from_str("{}").unwrap();
    let options = Options {
        params: &params,
        deps: &deps,
    };
    let connector = SharedIndexConnector {
        factory: Arc::clone(&deps.factory),
        cloud_target: Arc::clone(&deps.cloud_target),
        fallback_target: options.redis_target(),
    };
    assert!(connector.uses_cloud(&Url::parse(&format!("rediss://{authority}:6380/2")).unwrap()));
    assert!(!connector.uses_cloud(&Url::parse(&format!("redis://{authority}:6380/2")).unwrap()));
    assert!(!connector.uses_cloud(&Url::parse("rediss://other.example:6380/2").unwrap()));
    assert!(
        !connector.uses_cloud(&Url::parse(&format!("rediss://user@{authority}:6380")).unwrap())
    );
    assert!(
        !connector
            .uses_cloud(&Url::parse(&format!("rediss://:password@{authority}:6380")).unwrap())
    );
}
