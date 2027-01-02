use super::super::saved::resolve;
use super::{Error, route_probe};
use betterlite_auth::entity_model_access::resolved::ResolvedDeps;
use betterlite_router::{
    deployment_identity::spec::DeploymentSpec, model_catalog_lookup::alias::AliasMap,
    routing_groups::index::RoutingGroupIndex,
};
use betterlite_server_management::member_router_writes::{
    dependencies::MemberCatalog,
    fixtures::{caller, catalog, deployment, wiring::model_context},
};
use std::collections::BTreeMap;

pub(super) const ROUTER: &str = "auto_router/complexity_router";
fn saved_router(info: &str, model: &str) -> DeploymentSpec {
    let mut row = deployment("stored", model).unwrap();
    row.model_info = serde_json::from_str(info).unwrap();
    let settings = r#"{"complexity_router_config":{"tiers":{"SIMPLE":"saved"}},"complexity_router_default_model":"backup"}"#;
    row.litellm_params
        .extend(serde_json::from_str::<super::JsonObject>(settings).unwrap());
    row
}

pub(super) async fn lookup(
    id: Option<&str>,
    info: &str,
    model: &str,
    actor: &str,
) -> (Result<(), Error>, String, Option<String>, String) {
    let key = caller(&serde_json::from_str(actor).unwrap()).unwrap();
    let allowed = deployment("allowed", ROUTER).unwrap();
    let source = MemberCatalog {
        catalog: &catalog(vec![saved_router(info, model), allowed]),
        model_group_alias: &AliasMap::new(),
        routing_groups: &RoutingGroupIndex::default(),
        inferred_provider: &|_| None,
    };
    let deps = ResolvedDeps {
        teams: None,
        projects: None,
        admission: None,
        now: 0.0,
    };
    let mut request = route_probe(br#"{"prompt":"q","complexity_router_config":{},"router_name":"draft","team_id":"t","default_model":"new"}"#).unwrap();
    request.saved_model_id = id.map(str::to_owned);
    let aliases = BTreeMap::new();
    let models = model_context(&aliases);
    let result = Box::pin(resolve(&mut request, &key, &source, &models, &deps)).await;
    (
        result,
        request.router_name,
        request.default_model,
        serde_json::to_string(&request.config).unwrap(),
    )
}
