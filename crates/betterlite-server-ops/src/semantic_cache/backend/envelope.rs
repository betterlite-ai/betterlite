use async_trait::async_trait;
use betterlite_cache::backend::{BackendError as Error, CacheBackend, Ttl};
use betterlite_cache::cache_key::value::KeyValue;
use betterlite_cache::envelope::backend::EnvelopeBackend;
use betterlite_cache::envelope::lookup::{CacheLookup, SEMANTIC_SIMILARITY};
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_prompts::arguments::json::{Json, Object};

use super::{Prompt, SemanticBackend, adapter, field};

// StoredBackend drops the lookup. A semantic read must return its score to the envelope.
#[async_trait]
impl EnvelopeBackend for SemanticBackend {
    fn get_cache(&self, key: &str, _lookup: &mut CacheLookup) -> Result<Option<CacheValue>, Error> {
        CacheBackend::get_cache(self, key)
    }

    fn set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Error> {
        CacheBackend::set_cache(self, key, value, ttl)
    }

    async fn async_get_cache(
        &self,
        key: &str,
        lookup: &mut CacheLookup,
    ) -> Result<Option<CacheValue>, Error> {
        let mut metadata = Object::new();
        let projected = lookup.metadata.clone().map(KeyValue::Object);
        let prompt = Prompt {
            messages: field(lookup.messages.as_ref()).map_err(adapter)?,
            input: field(lookup.input.as_ref()).map_err(adapter)?,
            metadata: field(projected.as_ref()).map_err(adapter)?,
        };
        let reader = self.with_prompt(prompt);
        let hit = reader.read(key, Some(&mut metadata)).await?;
        if let Some(fields) = &mut lookup.metadata
            && let Some(Json::Number(score)) = metadata.get(SEMANTIC_SIMILARITY)
        {
            fields.insert(
                SEMANTIC_SIMILARITY.to_owned(),
                KeyValue::Number(score.clone()),
            );
        }
        Ok(hit)
    }

    async fn async_set_cache(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Error> {
        CacheBackend::async_set_cache(self, key, value, ttl).await
    }

    async fn batch_cache_write(&self, key: &str, value: CacheValue, ttl: Ttl) -> Result<(), Error> {
        CacheBackend::batch_cache_write(self, key, value, ttl).await
    }
}
