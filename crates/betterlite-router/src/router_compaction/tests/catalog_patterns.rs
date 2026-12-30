use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use crate::catalog_updates::catalog::DeploymentCatalog;
use crate::deployment_catalog::lookup::{early_deployments, pattern_deployments};
use crate::deployment_catalog::scope::litellm_model;
use crate::deployment_identity::spec::DeploymentSpec;

// name, id, litellm model, and the team that owns it with the public name it answers to
fn deployment(name: &str, id: &str, model: &str, team: Option<(&str, &str)>) -> DeploymentSpec {
    let params = JsonObject::from([(String::from("model"), Json::Text(model.to_owned()))]);
    let mut info = JsonObject::from([(String::from("id"), Json::Text(id.to_owned()))]);
    if let Some((owner, public)) = team {
        info.insert(String::from("team_id"), Json::Text(owner.to_owned()));
        info.insert(
            String::from("team_public_model_name"),
            Json::Text(public.to_owned()),
        );
    }
    DeploymentSpec::new(
        name.to_owned(),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

fn catalog_of(specs: Vec<DeploymentSpec>) -> DeploymentCatalog {
    let mut catalog = DeploymentCatalog::default();
    for spec in &specs {
        catalog.index_patterns(spec).unwrap();
    }
    catalog
        .model_names
        .extend(specs.iter().map(|spec| spec.model_name.clone()));
    for spec in specs {
        catalog.push(spec);
    }
    catalog
}

fn served(rows: &[DeploymentSpec]) -> Vec<String> {
    rows.iter()
        .map(|spec| format!("{}@{}", spec.id().unwrap_or_default(), litellm_model(spec)))
        .collect()
}

#[test]
fn a_wildcard_serves_the_model_the_caller_asked_for() {
    let catalog = catalog_of(vec![deployment("gpt-*", "w", "openai/gpt-*", None)]);
    let early = early_deployments(&catalog, &|_: &str| None, "gpt-5", None, false)
        .unwrap()
        .unwrap();
    assert_eq!(served(&early), ["w@openai/gpt-5"]);
    let direct = pattern_deployments(&catalog, &|_: &str| None, "gpt-5", None).unwrap();
    assert_eq!(served(&direct), ["w@openai/gpt-5"]);
    let none = early_deployments(&catalog, &|_: &str| None, "claude", None, false).unwrap();
    assert!(none.is_none());
}

#[rstest]
#[case::admin_reaches_the_team_name(true, Some("t1d@openai/m"))]
#[case::a_plain_caller_does_not(false, None)]
fn early_deployments_across_teams_need_an_admin(#[case] admin: bool, #[case] found: Option<&str>) {
    let team = deployment("internal", "t1d", "openai/m", Some(("t1", "team-gpt")));
    let catalog = catalog_of(vec![team]);
    let early = early_deployments(&catalog, &|_: &str| None, "team-gpt", None, admin).unwrap();
    let rows = early.map(|rows| served(&rows));
    assert_eq!(rows, found.map(|row| vec![row.to_owned()]));
}

#[test]
fn a_team_wildcard_serves_only_its_team() {
    let team = deployment("internal", "t1d", "openai/m", Some(("t1", "tm-*")));
    let catalog = catalog_of(vec![team]);
    let provider = |_: &str| -> Option<String> { None };
    let own = early_deployments(&catalog, &provider, "tm-5", Some("t1"), false).unwrap();
    assert_eq!(own.map(|rows| rows.len()), Some(1));
    let other = early_deployments(&catalog, &provider, "tm-5", Some("t2"), false).unwrap();
    assert!(other.is_none());
    let joined = pattern_deployments(&catalog, &provider, "tm-5", Some("t1")).unwrap();
    assert_eq!(joined.len(), 1);
    let alone = pattern_deployments(&catalog, &provider, "tm-5", None).unwrap();
    assert!(alone.is_empty());
}
