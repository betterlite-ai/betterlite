use super::shadow_eval_lifecycle::invalid;
use super::{ProbeOutput, error::OperationError as Error, random::InjectedRandom as Random};
use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::{Json as Field, Object};
use betterlite_router::cache_cost_routing::PreRoutingResponse;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::pre_routing_registry::support::load;
use betterlite_router::pre_routing_registry::{Request, attempt::record, bindings::Bindings};
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_value_store::{RoutingValueStore, StoreSettings};
use betterlite_router::tag_routing::request::tags_from_request_kwargs;
use futures_executor::block_on;
use serde::{Deserialize, Serialize};
use serde_json::{from_str, to_string};
use std::{collections::BTreeMap, sync::Arc};
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    model_list: Vec<JsonMap>,
    calls: Vec<Call>,
    keys: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    model: String,
    kwargs: Object,
    tier: Option<JsonMap>,
    deployment: Option<JsonMap>,
    delete: Option<String>,
}
pub type Output = BTreeMap<String, Vec<JsonMap>>;
pub(crate) fn run(input: &Input, _: &mut Random<'_>) -> Result<ProbeOutput, Error> {
    let settings = StoreSettings {
        max_size_in_memory: Some(128),
        default_ttl_seconds: None,
        max_size_per_item: None,
        loaded_max_size_per_item_kib: 1024,
    };
    let store = RoutingValueStore::new(settings, Arc::new(|| 0.0_f64)).map_err(invalid)?;
    let mut rows = input.model_list.clone();
    let mut attempts = Vec::new();
    for call in &input.calls {
        if let Some(id) = &call.delete {
            let removed = Json::Text(id.clone());
            rows.retain(|row| !matches!(row.get("model_info"), Some(Json::Object(data)) if data.get("id") == Some(&removed)));
        }
        let document = to_string(&BTreeMap::from([("model_list", &rows)])).map_err(invalid)?;
        let mut result = call.attempt(&document, &Bindings::Local(&store))?;
        result.retain(|key, _| key == "model" || input.keys.contains(key));
        attempts.push(result);
    }
    let output = Output::from([("attempts".to_owned(), attempts)]);
    Ok(ProbeOutput::PreRoutingRegistry(output))
}
impl Call {
    fn attempt(&self, text: &str, store: &Bindings<'_>) -> Result<JsonMap, Error> {
        let view = load(text).map_err(invalid)?;
        let parsed = &self.kwargs;
        let mut args: JsonMap = from_str(&to_string(parsed).map_err(invalid)?).map_err(invalid)?;
        let meta = parsed.get("metadata").and_then(Field::as_object);
        let team = meta.and_then(|data| data.get("user_api_key_team_id"));
        let team_id = team.and_then(Field::as_str);
        let mut call = Request {
            tags: tags_from_request_kwargs(Some(parsed), None),
            filter: args.get("enable_tag_filtering") == Some(&Json::Bool(true)),
            authority: Authority::default(),
            compaction: false,
        };
        call.authority.team_id = team_id;
        let name = block_on(view.resolve(&self.model, &mut args, store, &call)).map_err(invalid)?;
        let pick = view.select(&name, &call).map_err(invalid)?;
        let response = pick.as_ref().map(|_| PreRoutingResponse {
            model: "tier".to_owned(),
            messages: None,
            litellm_params: self.tier.clone(),
            session_affinity_ttl_seconds: None,
            routing_decision: None,
        });
        let forwarded = record(&mut args, pick.as_ref(), response.as_ref(), false);
        if let Some(params) = &self.deployment {
            forwarded.before_deployment(&mut args, params);
        }
        let model = response.map_or(Json::Null, |route| Json::Text(route.model));
        args.insert("model".to_owned(), model);
        Ok(args)
    }
}
