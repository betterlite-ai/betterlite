use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_core::cost::call_price::model_names::names_for;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupSettings, NoHfConfig};
use betterlite_models::decisions::Json;
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::lemonade_model_metadata::{ModelInfoClient, ModelInfoRequest};
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tokio::runtime::Builder;

pub(crate) struct Op;

#[derive(Deserialize)]
pub(crate) struct Input {
    catalog: BTreeMap<String, Json>,
    model: String,
    provider: Option<String>,
    lookups: u8,
    answers: Vec<Answer>,
}

#[derive(Deserialize)]
struct Answer {
    status: u16,
    body: Option<String>,
}

struct Script<'case> {
    answers: &'case [Answer],
    fetches: &'case AtomicUsize,
}

impl ModelInfoClient for Script<'_> {
    type Error = NoHfConfig;

    fn get(
        &self,
        _request: &ModelInfoRequest,
    ) -> impl Future<Output = Result<FetchResponse, Self::Error>> + Send {
        let index = self.fetches.fetch_add(1, Ordering::SeqCst);
        let answer = self.answers.get(index).or_else(|| self.answers.last());
        ready(
            answer
                .map(|reply| {
                    let body = reply
                        .body
                        .as_deref()
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec();
                    FetchResponse::new(reply.status, Vec::new(), body)
                })
                .ok_or(NoHfConfig),
        )
    }
}

#[derive(Serialize)]
struct Output {
    record: Option<BTreeMap<String, Json>>,
    fetches: usize,
}

fn lookup_settings() -> LookupSettings {
    LookupSettings {
        known_model_names: BTreeSet::new(),
        custom_providers: BTreeSet::new(),
        environment: BTreeMap::new(),
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    }
}

fn json_scalar(value: Scalar) -> Json {
    match value {
        Scalar::Null => Json::Null,
        Scalar::Bool(flag) => Json::Bool(flag),
        Scalar::Number(number) => Json::Number(number),
        Scalar::Text(text) => Json::Text(text),
        Scalar::Array(items) => Json::List(vec![Json::Null; items.len()]),
        Scalar::Object(_) => Json::Object(IndexMap::new()),
    }
}

fn record_json(record: PriceRecord) -> BTreeMap<String, Json> {
    record
        .into_iter()
        .map(|(name, value)| (name, json_scalar(value)))
        .collect()
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let fetches = AtomicUsize::new(0);
        let hf = HfConfigClient {
            client: Script {
                answers: &input.answers,
                fetches: &fetches,
            },
            base_url: HF_CONFIG_BASE_URL.to_owned(),
        };
        let lookup = CatalogLookup::with_model_info(
            &serde_json::to_vec(&input.catalog)?,
            lookup_settings(),
            hf,
            ModelInfoCache::new(64),
        )
        .or_value_error()?;
        let runtime = Builder::new_current_thread().enable_time().build()?;
        let provider = input.provider.as_deref();
        runtime.block_on(async {
            for _ in 0..input.lookups {
                lookup
                    .prefetch_model_info(&input.model, provider, None)
                    .await;
            }
            let resolution = lookup.resolution();
            let record = names_for(&input.model, provider, None, &lookup, &resolution)
                .ok()
                .and_then(|names| {
                    lookup.effective_model_info(&names.model, Some(names.provider.as_str()))
                })
                .map(record_json);
            Ok(serde_json::to_value(Output {
                record,
                fetches: fetches.load(Ordering::SeqCst),
            })?)
        })
    }
}
