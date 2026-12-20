use std::sync::Arc;

use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_tool_namespaces::records::{
    CacheWrite, FunctionRecord, ToolCallRecord,
};
use betterlite_core::api::responses_tool_results::tool_output::store_tool_calls;
use betterlite_models::decisions::Json;
use betterlite_router::compaction_history::compactor::native_prefix;
use betterlite_router::compaction_history::prefix::CachedPrefix;
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallSeed {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    request: Json,
    items: Vec<Json>,
    tools: Vec<Json>,
    calls: Vec<CallSeed>,
}

fn cache_write(call: &CallSeed) -> CacheWrite {
    CacheWrite {
        key: call.id.clone(),
        value: ToolCallRecord {
            id: call.id.clone(),
            kind: "function".to_owned(),
            function: FunctionRecord {
                name: call.name.clone(),
                arguments: Json::Text(call.arguments.clone()),
                status: None,
                provider_specific_fields: None,
            },
            provider_specific_fields: None,
        },
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).or_value_error()?;
        let writes: Vec<CacheWrite> = input.calls.iter().map(cache_write).collect();
        store_tool_calls(&cache, writes);
        let converter = CachedPrefix {
            cache: Arc::new(cache),
            limits: ApiLimits::default(),
        };
        let converted = native_prefix(&input.items, &input.tools, &input.request, &converter)
            .or_value_error()?;
        Ok(json!({"messages": converted.messages, "tools": converted.tools}))
    }
}
