use crate::engine::Engine;
use crate::engine::assets;
use crate::engine::error::EngineError;
use crate::engine::fetch::{FetchError, TiktokenFetcher};
use crate::engine::hub::{HubDownloader, HubError};
use crate::engine::huggingface::HuggingFaceEngine;
use crate::engine::limits::{BuildJob, CountingService};
use crate::engine::tiktoken::{Encoding, TiktokenEngine};
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use lru::LruCache;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};
use thiserror::Error;
const CUSTOM_CACHE: usize = 64;
const DEFAULT_REVISION: &str = "main";
const COHERE_REPO: &str = "Xenova/c4ai-command-r-v01-tokenizer";
const LLAMA2_REPO: &str = "hf-internal-testing/llama-tokenizer";
const LLAMA3_REPO: &str = "Xenova/llama-3-tokenizer";
#[derive(Debug, Clone)]
pub struct CustomTokenizer {
    pub identifier: String,
    pub revision: String,
    pub auth_token: Option<SecretString>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenizerType {
    OpenAi,
    HuggingFace,
}
#[derive(Debug, Error)]
pub enum SelectionError {
    #[error("the custom tokenizer could not be downloaded")]
    Hub(#[from] HubError),
    #[error("the bundled tokenizer could not be fetched")]
    Fetch(#[from] FetchError),
    #[error("the tokenizer could not be built")]
    Engine(#[from] EngineError),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    OpenAi,
    Cohere,
    Anthropic,
    Llama2,
    Llama3,
}
type CustomKey = (String, String, Option<String>);

#[derive(Clone, Default)]
struct TokenizerModels {
    cohere: BTreeSet<String>,
    anthropic: BTreeSet<String>,
}

impl TokenizerModels {
    fn grown(snapshot: &CatalogSnapshot, previous: Option<&Self>) -> Self {
        let mut models = previous.cloned().unwrap_or_default();
        // The adopted map contains aliases as well as canonical model names.
        for name in snapshot.catalog.lookup.keys() {
            let Some(entry) = snapshot.catalog.metadata(name) else {
                continue;
            };
            let names = match entry.provider {
                "cohere" => &mut models.cohere,
                "anthropic" => &mut models.anthropic,
                _ => continue,
            };
            names.insert(name.clone());
        }
        models
    }

    fn kind(&self, model: &str) -> Option<Kind> {
        if self.cohere.contains(model) && model.contains("command-r") {
            return Some(Kind::Cohere);
        }
        if self.anthropic.contains(model) && !model.contains("claude-3") {
            return Some(Kind::Anthropic);
        }
        let lowered = model.to_lowercase();
        if lowered.contains("llama-2") || lowered.contains("replicate") {
            return Some(Kind::Llama2);
        }
        if lowered.contains("llama-3") {
            return Some(Kind::Llama3);
        }
        None
    }
}

pub struct Selector {
    fetcher: Arc<TiktokenFetcher>,
    hub: Arc<HubDownloader>,
    model_cost: Arc<CatalogStore>,
    models: CatalogDerived<TokenizerModels>,
    counter: Arc<CountingService>,
    disable_hf_tokenizer_download: bool,
    kinds: Mutex<BTreeMap<Kind, Engine>>,
    encodings: Mutex<BTreeMap<Encoding, Engine>>,
    custom: Mutex<LruCache<CustomKey, Engine>>,
}
impl Selector {
    #[must_use]
    pub fn new(
        fetcher: Arc<TiktokenFetcher>,
        hub: Arc<HubDownloader>,
        model_cost: Arc<CatalogStore>,
        counter: Arc<CountingService>,
        disable_hf_tokenizer_download: bool,
    ) -> Self {
        let capacity = NonZeroUsize::new(CUSTOM_CACHE).unwrap_or(NonZeroUsize::MIN);
        let models = CatalogDerived::default();
        drop(models.get(&model_cost.load(), TokenizerModels::grown));
        Self {
            fetcher,
            hub,
            model_cost,
            models,
            counter,
            disable_hf_tokenizer_download,
            kinds: Mutex::new(BTreeMap::new()),
            encodings: Mutex::new(BTreeMap::new()),
            custom: Mutex::new(LruCache::new(capacity)),
        }
    }
    pub async fn select(
        &self,
        model: &str,
        custom: Option<&CustomTokenizer>,
    ) -> Result<(Engine, TokenizerType), SelectionError> {
        if let Some(tokenizer) = custom {
            return self.select_custom(tokenizer).await;
        }
        self.select_from(model, &self.model_cost.load()).await
    }
    pub(crate) async fn select_from(
        &self,
        model: &str,
        snapshot: &Arc<CatalogSnapshot>,
    ) -> Result<(Engine, TokenizerType), SelectionError> {
        if !self.disable_hf_tokenizer_download
            && let Some(kind) = self
                .models
                .get(snapshot, TokenizerModels::grown)
                .kind(model)
        {
            match self.load_kind(kind).await {
                Ok(engine) => return Ok((engine, TokenizerType::HuggingFace)),
                Err(error) => tracing::debug!("Error selecting tokenizer: {error}"),
            }
        }
        let engine = self.load_kind(Kind::OpenAi).await?;
        Ok((engine, TokenizerType::OpenAi))
    }
    async fn select_custom(
        &self,
        custom: &CustomTokenizer,
    ) -> Result<(Engine, TokenizerType), SelectionError> {
        let key: CustomKey = (
            custom.identifier.clone(),
            custom.revision.clone(),
            custom
                .auth_token
                .as_ref()
                .map(|token| hex::encode(Sha256::digest(token.expose_secret().as_bytes()))),
        );
        let cached = self
            .custom
            .lock()
            .ok()
            .and_then(|mut cache| cache.get(&key).cloned());
        if let Some(found) = cached {
            return Ok((found, TokenizerType::HuggingFace));
        }
        tracing::debug!(
            "Loading custom HuggingFace tokenizer {} (revision {})",
            custom.identifier,
            custom.revision
        );
        let bytes = self
            .hub
            .download(
                &custom.identifier,
                &custom.revision,
                custom.auth_token.as_ref(),
            )
            .await?;
        let engine = self.build_huggingface(bytes).await?;
        if let Ok(mut cache) = self.custom.lock() {
            cache.put(key, engine.clone());
        }
        Ok((engine, TokenizerType::HuggingFace))
    }
    pub async fn load_kind(&self, kind: Kind) -> Result<Engine, SelectionError> {
        if let Some(found) = self
            .kinds
            .lock()
            .ok()
            .and_then(|cache| cache.get(&kind).cloned())
        {
            return Ok(found);
        }
        let engine = match kind {
            Kind::OpenAi => self.encoding(Encoding::Cl100kBase).await?,
            Kind::Anthropic => {
                let bytes = assets::ANTHROPIC.to_vec();
                self.build_huggingface(bytes).await?
            }
            Kind::Cohere => self.download_kind(COHERE_REPO).await?,
            Kind::Llama2 => self.download_kind(LLAMA2_REPO).await?,
            Kind::Llama3 => self.download_kind(LLAMA3_REPO).await?,
        };
        if let Ok(mut cache) = self.kinds.lock() {
            cache.insert(kind, engine.clone());
        }
        Ok(engine)
    }
    // the Counter asks here too, so a counting call builds each encoding once instead of once per side
    pub async fn encoding(&self, encoding: Encoding) -> Result<Engine, SelectionError> {
        if let Some(found) = self
            .encodings
            .lock()
            .ok()
            .and_then(|cache| cache.get(&encoding).cloned())
        {
            return Ok(found);
        }
        let data = self.fetcher.data(encoding).await?;
        let job = tokenizer_job(encoding, data);
        let engine = self.counter.build(job).await?;
        if let Ok(mut cache) = self.encodings.lock() {
            cache.insert(encoding, engine.clone());
        }
        Ok(engine)
    }
    async fn build_huggingface(&self, bytes: Vec<u8>) -> Result<Engine, SelectionError> {
        let job = huggingface_job(bytes);
        let engine = self.counter.build(job).await?;
        Ok(engine)
    }
    async fn download_kind(&self, repository: &str) -> Result<Engine, SelectionError> {
        let bytes = self
            .hub
            .download(repository, DEFAULT_REVISION, None)
            .await?;
        self.build_huggingface(bytes).await
    }
}
fn tokenizer_job(encoding: Encoding, data: Vec<u8>) -> BuildJob {
    Box::new(move || {
        let engine = TiktokenEngine::from_bpe_file(encoding, &data)?;
        Ok(Engine::Tiktoken(Arc::new(engine)))
    })
}
fn huggingface_job(bytes: Vec<u8>) -> BuildJob {
    Box::new(move || {
        let engine = HuggingFaceEngine::from_bytes(&bytes)?;
        Ok(Engine::HuggingFace(Arc::new(engine)))
    })
}
