use super::resolver::MetadataCacheKind as Cache;
use betterlite_logging::fields::usage::Usage;
use betterlite_models::cost_usage::server_tool_projection::{
    ServerToolRecord, web_search_requests,
};
use betterlite_models::decisions::Json;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_models::price_lookup::PriceLookup as _;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::tool_fees::error::LookupFailed;
use betterlite_models::tool_fees::model_info::{Rate, SearchContextRates, ToolModelInfo};
use betterlite_models::tool_fees::ports::ToolPriceSource;
use betterlite_models::tool_signals::response::{
    ToolBillingResponse, includes_file_search_call, includes_web_search_call,
};
use serde::Deserialize;
use std::sync::{Arc, Mutex, PoisonError};

use super::args::CompletionArgs;
use super::lookup::{CatalogLookup, LoadedLookup};
use crate::cost::prepare::ResponseView;
use crate::cost::usage::ResponseKind;
// Maps and web search share the same provider-prefix retry.
#[must_use]
pub fn tool_metadata(
    args: &CompletionArgs<'_>,
    provider: &str,
    usage: Option<&Usage>,
) -> Option<Cache> {
    let tools = &args.charge.tools;
    let maps = usage
        .and_then(|value| value.prompt_tokens_details.as_ref())
        .and_then(|details| details.get("google_maps_grounding_requests"));
    let responses = matches!(args.billing.response, Some(ResponseView::Typed(view)) if view.kind == ResponseKind::Responses);
    let search = if matches!(tools.response, ToolBillingResponse::Responses(_)) {
        includes_web_search_call(&tools.response)
    } else {
        !responses
            && (includes_web_search_call(&tools.response) || usage.is_some_and(reports_search))
    };
    if tools.google_maps_requests.is_some() || matches!(maps, Some(Json::Number(_))) || search {
        Some(Cache::Tool)
    } else if includes_file_search_call(&tools.response) || provider == "azure" {
        Some(Cache::Full)
    } else {
        None
    }
}
fn reports_search(usage: &Usage) -> bool {
    let details = [
        usage.server_tool_use.as_ref(),
        usage.prompt_tokens_details.as_ref(),
    ];
    if details
        .into_iter()
        .any(|fields| web_search_requests(fields.map(ServerToolRecord::Mapping)).is_some())
    {
        return true;
    }
    let Some(Json::Object(server)) = usage.extras.get("server_side_tool_usage_details") else {
        return false;
    };
    matches!(server.get("web_search_calls"), Some(Json::Number(number)) if number.as_u64().is_some_and(|count| count > 0))
}

const CODE_SESSION_KEY: &str = "code_interpreter_cost_per_session";

// A price key keeps whether it is missing, null or a number; any other shape reads as missing.
type Cell = Option<Option<Scalar>>;

fn scalar_rate(value: &Scalar) -> Rate {
    match value {
        Scalar::Number(number) => {
            parse_decimal_lexeme(&number.to_string()).map_or(Rate::Absent, Rate::Value)
        }
        Scalar::Null => Rate::Null,
        Scalar::Bool(_) | Scalar::Text(_) | Scalar::Array(_) | Scalar::Object(_) => Rate::Absent,
    }
}

fn rate(cell: Cell) -> Rate {
    match cell {
        Some(None) => Rate::Null,
        Some(Some(value)) => scalar_rate(&value),
        None => Rate::Absent,
    }
}

#[derive(Deserialize)]
struct ProjectedKey {
    key: String,
}

#[derive(Deserialize, Default)]
struct ContextRates {
    #[serde(
        default,
        rename = "search_context_size_low",
        with = "serde_with::rust::double_option"
    )]
    low: Cell,
    #[serde(
        default,
        rename = "search_context_size_medium",
        with = "serde_with::rust::double_option"
    )]
    medium: Cell,
    #[serde(
        default,
        rename = "search_context_size_high",
        with = "serde_with::rust::double_option"
    )]
    high: Cell,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    litellm_provider: Option<String>,
    #[serde(default)]
    search_context_cost_per_query: Option<ContextRates>,
    #[serde(
        default,
        rename = "file_search_cost_per_gb_per_day",
        with = "serde_with::rust::double_option"
    )]
    file_search_gb_day: Cell,
    #[serde(default, with = "serde_with::rust::double_option")]
    file_search_cost_per_1k_calls: Cell,
    #[serde(
        default,
        rename = "vector_store_cost_per_gb_per_day",
        with = "serde_with::rust::double_option"
    )]
    vector_store_gb_day: Cell,
    #[serde(
        default,
        rename = "computer_use_input_cost_per_1k_tokens",
        with = "serde_with::rust::double_option"
    )]
    computer_input_1k: Cell,
    #[serde(
        default,
        rename = "computer_use_output_cost_per_1k_tokens",
        with = "serde_with::rust::double_option"
    )]
    computer_output_1k: Cell,
    #[serde(
        default,
        rename = "code_interpreter_cost_per_session",
        with = "serde_with::rust::double_option"
    )]
    code_session: Cell,
}

// The last attempt that read tool metadata, saved for the deferred metadata prefetch.
#[derive(Default)]
pub struct ToolReads {
    winner: Mutex<Option<(String, Option<String>)>>,
}
impl ToolReads {
    pub fn record(&self, model: &str, provider: Option<&str>) {
        let mut winner = self.winner.lock().unwrap_or_else(PoisonError::into_inner);
        let replace = winner
            .as_ref()
            .is_none_or(|(old, _)| old.as_str() != model || provider.is_some());
        if replace {
            *winner = Some((model.to_owned(), provider.map(str::to_owned)));
        }
    }
    #[must_use]
    pub fn winner(&self) -> Option<(String, Option<String>)> {
        self.winner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}
pub struct RecordedSource<'source, Source: ?Sized> {
    pub source: &'source Source,
    pub reads: Arc<ToolReads>,
}
impl<Source: ToolPriceSource + Sync + ?Sized> ToolPriceSource for RecordedSource<'_, Source> {
    fn model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<ToolModelInfo, LookupFailed> {
        self.reads.record(model, custom_llm_provider);
        self.source.model_info(model, custom_llm_provider)
    }
    fn container_session_rate(&self, provider: &str) -> Result<Rate, LookupFailed> {
        self.source.container_session_rate(provider)
    }
}
impl<Client: ModelInfoClient> ToolPriceSource for LoadedLookup<'_, Client> {
    fn model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<ToolModelInfo, LookupFailed> {
        let raw = self
            .full_raw(model, custom_llm_provider)
            .ok_or(LookupFailed)?;
        let entry: Entry = serde_json::from_str(raw.get()).map_err(|_source| LookupFailed)?;
        let context = entry.search_context_cost_per_query.unwrap_or_default();
        Ok(ToolModelInfo {
            litellm_provider: entry.litellm_provider,
            search_context: SearchContextRates {
                low: rate(context.low),
                medium: rate(context.medium),
                high: rate(context.high),
            },
            file_search_per_gb_per_day: rate(entry.file_search_gb_day),
            file_search_per_1k_calls: rate(entry.file_search_cost_per_1k_calls),
            vector_store_per_gb_per_day: rate(entry.vector_store_gb_day),
            computer_input_per_1k: rate(entry.computer_input_1k),
            computer_output_per_1k: rate(entry.computer_output_1k),
            code_interpreter_per_session: rate(entry.code_session),
        })
    }

    // Ports _get_code_interpreter_cost_from_model_map: resolve the container entry, then read its raw rate.
    fn container_session_rate(&self, provider: &str) -> Result<Rate, LookupFailed> {
        let container = format!("{provider}/container");
        let projected = self
            .full_raw(&container, Some(provider))
            .ok_or(LookupFailed)?;
        let located: ProjectedKey =
            serde_json::from_str(projected.get()).map_err(|_source| LookupFailed)?;
        let entry = self.raw_cost_map_entry(&located.key).ok_or(LookupFailed)?;
        Ok(entry
            .get(CODE_SESSION_KEY)
            .map_or(Rate::Absent, scalar_rate))
    }
}

impl<Client: ModelInfoClient> ToolPriceSource for CatalogLookup<Client> {
    fn model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<ToolModelInfo, LookupFailed> {
        self.load().model_info(model, custom_llm_provider)
    }
    fn container_session_rate(&self, provider: &str) -> Result<Rate, LookupFailed> {
        self.load().container_session_rate(provider)
    }
}
