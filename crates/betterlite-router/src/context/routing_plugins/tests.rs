#![cfg(test)]

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json as ModelJson;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::arguments::json::{Json, Object};
use rstest::rstest;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::route::{PromptInputs, RouteKind, RoutePolicy};
use crate::router_core::services::RouteServices;
use crate::router_core::tests::support::{
    NoLimits, NoServices, Providers, route_context, route_request,
};
use crate::routing_plugins::error::PluginCallError;
use crate::routing_plugins::{RoutingContext, RoutingPlugin};
use crate::static_eligibility::request::RequestFacts;

use super::apply;

fn deployment(model: &str) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert("model".to_owned(), ModelJson::Text(model.to_owned()));
    DeploymentSpec {
        model_name: "group".to_owned(),
        litellm_params: params,
        model_info: JsonObject::new(),
        extra: JsonObject::new(),
    }
}

fn kwargs(channel: &str, kept: Json) -> Object {
    let mut metadata = Object::new();
    metadata.insert("_routing_plugin_candidate_models".to_owned(), kept);
    let mut object = Object::new();
    object.insert(channel.to_owned(), Json::Object(metadata));
    object
}

fn names(models: &[&str]) -> Json {
    Json::List(
        models
            .iter()
            .map(|model| Json::Text((*model).to_owned()))
            .collect(),
    )
}

#[rstest]
#[case::narrowed_metadata(kwargs("metadata", names(&["openai/b"])), false, &["openai/b"])]
#[case::litellm_metadata_channel(kwargs("litellm_metadata", names(&["openai/a"])), false, &["openai/a"])]
#[case::empty_list_denies(kwargs("metadata", names(&[])), false, &[])]
#[case::unknown_model_denies(kwargs("metadata", names(&["openai/z"])), false, &[])]
#[case::absent_key_passes(Object::new(), false, &["openai/a", "openai/b"])]
#[case::non_list_passes(kwargs("metadata", Json::Text("openai/a".to_owned())), false, &["openai/a", "openai/b"])]
#[case::specific_deployment_passes(kwargs("metadata", names(&[])), true, &["openai/a", "openai/b"])]
#[tokio::test]
async fn routing_plugins_boundaries(
    #[case] request_kwargs: Object,
    #[case] specific: bool,
    #[case] expected: &[&str],
) {
    let plugged = Plugged(vec![Arc::new(Inert)]);
    let kept = filtered(&plugged, &request_kwargs, specific).await;
    assert_eq!(kept, models(expected));
    // the same request on a router without plugins keeps the whole pool, whatever the client sent
    let plain = filtered(&NoServices, &request_kwargs, specific).await;
    assert_eq!(plain, models(&["openai/a", "openai/b"]));
}

struct Inert;

#[async_trait]
impl RoutingPlugin for Inert {
    async fn run(&self, _context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        Err(PluginCallError::Unavailable)
    }
}

struct Plugged(Vec<Arc<dyn RoutingPlugin>>);

impl RouteServices for Plugged {
    fn routing_plugins(&self) -> Vec<Arc<dyn RoutingPlugin>> {
        self.0.clone()
    }
}

fn models(expected: &[&str]) -> Vec<ModelJson> {
    expected
        .iter()
        .map(|model| ModelJson::Text((*model).to_owned()))
        .collect()
}

async fn filtered(
    services: &dyn RouteServices,
    request_kwargs: &Object,
    specific: bool,
) -> Vec<ModelJson> {
    let facts = RequestFacts::default();
    let mut request = route_request("group", &facts);
    request.specific_deployment = specific;
    let (limits, params) = (NoLimits, Providers::Unknown);
    let mut route = route_context(&request, services, &limits, &params);
    route.policy = RoutePolicy {
        enable_pre_call_checks: false,
        drop_params: false,
        prompt: PromptInputs {
            messages: None,
            request_kwargs: Some(request_kwargs),
        },
        kind: RouteKind::Selection,
        tags: None,
    };
    let pool = CandidateSet {
        deployments: vec![deployment("openai/a"), deployment("openai/b")],
    };
    let kept = apply(pool, &route).await.unwrap();
    kept.deployments
        .into_iter()
        .filter_map(|spec| spec.litellm_params.get("model").cloned())
        .collect()
}
