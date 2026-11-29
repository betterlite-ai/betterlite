use std::fmt;

use betterlite_models::decisions::Json;
use rand::Rng;

use crate::fallback_attempts::engine::{FallbackRun, FallbackSuccessors, run as fallback_run};
use crate::fallback_attempts::targets::update_kwargs_before_fallbacks;
use crate::model_catalog_lookup::alias::AliasMap;
use crate::router_core::headers::Response;
use crate::router_predicates::JsonMap;
use crate::search_tool_routing::attempt::{SearchCall, SearchSource};
use crate::search_tool_routing::entry::SearchToolList;
use crate::search_tool_routing::error::{SearchRunError, SearchToolRoutingError};

// async_search_with_fallbacks' metadata_variable_name: a search carries the router bucket under litellm_metadata
const METADATA_KEY: &str = "litellm_metadata";

// What one search call routes with: the shared tool list, the caller's search function and the alias map.
pub struct SearchRoute<'route, F: ?Sized> {
    pub list: &'route SearchToolList,
    pub search: &'route F,
    pub aliases: &'route AliasMap,
}

impl<F: ?Sized> fmt::Debug for SearchRoute<'_, F> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SearchRoute")
            .field("list", self.list)
            .field("aliases", self.aliases)
            .finish_non_exhaustive()
    }
}

// async_search_with_fallbacks: name the call's tool, stamp the kwargs, then let the fallback engine route it.
pub async fn run_search_with_fallbacks<F, D, R>(
    route: SearchRoute<'_, F>,
    mut call_params: JsonMap,
    run: &FallbackRun<'_>,
    successors: &mut D,
    random: &mut R,
) -> Result<Response, SearchRunError>
where
    F: SearchCall + Send + Sync + ?Sized,
    D: FallbackSuccessors,
    R: Rng + Send,
{
    let name = search_tool_name(&call_params)?;
    call_params.insert(String::from("model"), Json::Text(name.clone()));
    update_kwargs_before_fallbacks(&mut call_params, &name, route.aliases, METADATA_KEY)?;
    log_search(&name, route.list);
    let mut source = SearchSource {
        list: route.list,
        search: route.search,
    };
    let response = fallback_run(&mut source, successors, &mut call_params, run, random).await?;
    Ok(response)
}

// kwargs.get("search_tool_name", kwargs.get("model")): only a missing key falls back, and the name must be text
fn search_tool_name(call_params: &JsonMap) -> Result<String, SearchToolRoutingError> {
    let raw = call_params
        .get("search_tool_name")
        .or_else(|| call_params.get("model"));
    match raw {
        Some(Json::Text(name)) if !name.is_empty() => Ok(name.clone()),
        None | Some(_) => Err(SearchToolRoutingError::NameRequired),
    }
}

fn log_search(name: &str, list: &SearchToolList) {
    let available: Vec<Option<String>> = list
        .snapshot()
        .iter()
        .map(|entry| entry.search_tool_name.clone())
        .collect();
    tracing::debug!(
        "Inside SearchAPIRouter.async_search_with_fallbacks() - search_tool_name: {name}, Available Search Tools: {available:?}"
    );
}
