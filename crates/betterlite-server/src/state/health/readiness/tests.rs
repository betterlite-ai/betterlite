#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::redis_semantic_cache::ports::{SemanticEmbedError, SemanticEmbedder};
use betterlite_prompts::valkey_semantic_cache::ValkeySemanticCache;
use betterlite_prompts::valkey_semantic_cache::error::ValkeySemanticError;
use betterlite_prompts::valkey_semantic_cache::options::{ValkeyEnv, ValkeySemanticOptions};
use betterlite_prompts::valkey_semantic_cache::ports::{
    DocMapping, Hit, IndexSchema, KnnQuery, ValkeyConnector, ValkeyIndex,
};
use betterlite_server_ops::semantic_cache::{SemanticBackend, backend::Prompt};
use rstest::rstest;
use secrecy::SecretString;

use super::{CacheReport, cache_report};

struct FakeIndex(bool);

#[async_trait]
impl ValkeyIndex for FakeIndex {
    async fn ft_create(
        &self,
        _name: &str,
        _schema: &IndexSchema,
    ) -> Result<(), ValkeySemanticError> {
        panic!("readiness attempted to create the cache index");
    }

    async fn ft_info(&self, name: &str) -> Result<Json, ValkeySemanticError> {
        assert_eq!(name, "health-index");
        if self.0 {
            return Err(ValkeySemanticError::MalformedIndexInfo);
        }
        Ok(Json::Text(String::from("index reply")))
    }

    async fn ft_search(
        &self,
        _name: &str,
        _query: &KnnQuery,
        _vector: &[u8],
    ) -> Result<Vec<Hit>, ValkeySemanticError> {
        panic!("readiness searched the cache");
    }

    async fn store_hash(
        &self,
        _key: &str,
        _fields: &DocMapping,
        _ttl: Option<i64>,
    ) -> Result<(), ValkeySemanticError> {
        panic!("readiness wrote to the cache");
    }
}

#[async_trait]
impl ValkeyConnector for FakeIndex {
    async fn connect(
        &self,
        _url: &SecretString,
    ) -> Result<Arc<dyn ValkeyIndex>, ValkeySemanticError> {
        panic!("the fixture already supplied the Valkey index");
    }
}

#[async_trait]
impl SemanticEmbedder for FakeIndex {
    async fn embed(
        &self,
        _prompt: &str,
        _metadata: Option<&Object>,
    ) -> Result<Vec<f32>, SemanticEmbedError> {
        panic!("readiness embedded a prompt");
    }
}

#[rstest]
#[case::index(false, "index reply")]
#[case::failure(
    true,
    "index does not exist - error: the FT.INFO reply from Valkey is malformed"
)]
#[tokio::test]
async fn readiness_reports_valkey_index(#[case] fails: bool, #[case] expected: &str) {
    let options = ValkeySemanticOptions {
        host: None,
        port: None,
        password: None,
        redis_url: None,
        similarity_threshold: Some(0.9_f64),
        embedding_model: None,
        index_name: Some(String::from("health-index")),
        embedding_max_input_tokens: None,
        embedding_timeout: 1.0_f64,
        ssl: false,
        startup_nodes: Vec::new(),
        index: Some(Arc::new(FakeIndex(fails))),
    };
    let cache = ValkeySemanticCache::new(
        options,
        ValkeyEnv::default(),
        Arc::new(FakeIndex(fails)),
        Arc::new(FakeIndex(fails)),
    )
    .unwrap();
    let backend = SemanticBackend::Valkey(Arc::new(cache), Prompt::default());
    assert_eq!(
        cache_report("valkey-semantic", Some(&backend)).await,
        CacheReport::Semantic {
            cache_type: String::from("valkey-semantic"),
            index_info: Json::Text(expected.to_owned()),
        }
    );
}
