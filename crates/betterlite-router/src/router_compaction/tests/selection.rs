use std::collections::BTreeMap;

use betterlite_models::model_registration::JsonObject;

use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::deployment_catalog::error::CatalogLookupError;
use crate::deployment_catalog::lookup::CatalogResolver;
use crate::deployment_catalog::types::{Authority, CandidateView, Candidates, LookupRequest};
use crate::deployment_identity::spec::DeploymentSpec;

struct OpenView;

impl CandidateView for OpenView {
    fn routing_group(&self, _: &str, _: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        None
    }

    fn filter_access_groups(
        &self,
        _: &str,
        deployments: Vec<DeploymentSpec>,
        _: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        deployments
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        _: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(deployments)
    }

    fn default_fallback(&self) -> Option<String> {
        None
    }

    fn inferred_provider(&self, _: &str) -> Option<String> {
        None
    }
}

fn marker_deployment() -> DeploymentSpec {
    let params: JsonObject =
        serde_json::from_str(r#"{"model":"auto_router/complexity_router"}"#).unwrap();
    let info: JsonObject = serde_json::from_str(
        r#"{"id":"dep-t1","team_id":"t1","team_public_model_name":"team-compact"}"#,
    )
    .unwrap();
    DeploymentSpec::new(
        String::from("internal"),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

#[test]
fn a_pending_team_marker_stays_selectable_for_its_team() {
    let mut catalog = DeploymentCatalog::default();
    let deployment = marker_deployment();
    catalog.index_patterns(&deployment).unwrap();
    catalog.model_names.insert(String::from("internal"));
    catalog.push(deployment);
    let aliases = BTreeMap::<String, String>::new();
    let map = BTreeMap::<String, String>::new();
    let view = OpenView;
    let resolver = CatalogResolver {
        catalog: &catalog,
        model_group_alias: &aliases,
        model_alias_map: &map,
        view: &view,
    };
    let request = LookupRequest {
        model: "team-compact",
        specific_deployment: false,
        authority: Authority {
            team_id: Some("t1"),
            proxy_admin: false,
        },
    };
    let found = resolver.resolve_compaction(&request).unwrap();
    assert_eq!(found.group, "team-compact");
    assert!(matches!(&found.candidates, Candidates::Pool(_)));
    let members: Vec<&str> = found
        .candidates
        .deployments()
        .iter()
        .filter_map(DeploymentSpec::id)
        .collect();
    assert_eq!(members, ["dep-t1"]);
}
