use std::collections::BTreeSet;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;

use super::super::models::{RouterModels, deployment_model_name, models_served_by_group};
use super::support::model_params;
use crate::proxy_router::tests::{load_config, router_from_config};

struct SingleModelRouter {
    model: Option<&'static str>,
}

impl RouterModels for SingleModelRouter {
    fn group_deployments(&self, _group: &str) -> Result<Vec<DeploymentSpec>, LookupError> {
        let mut litellm_params = JsonObject::new();
        if let Some(model) = self.model {
            litellm_params.insert("model".to_owned(), Json::Text(model.to_owned()));
        }
        Ok(vec![DeploymentSpec {
            model_name: "group".to_owned(),
            litellm_params,
            model_info: JsonObject::new(),
            extra: JsonObject::new(),
        }])
    }
}

struct FailingRouter;

impl RouterModels for FailingRouter {
    fn group_deployments(&self, _group: &str) -> Result<Vec<DeploymentSpec>, LookupError> {
        Err(LookupError::InvalidRow { index: 0 })
    }
}

fn served(model: Option<&'static str>) -> BTreeSet<String> {
    models_served_by_group(&SingleModelRouter { model }, "group").unwrap()
}

#[test]
fn deployment_model_name_drops_the_provider_prefix() {
    assert_eq!(
        deployment_model_name(&model_params(r#"{"model": "openai/gpt-4o"}"#)),
        "gpt-4o"
    );
    assert_eq!(
        deployment_model_name(&model_params(r#"{"model": "azure/gpt-4o"}"#)),
        "gpt-4o"
    );
    assert_eq!(
        deployment_model_name(&model_params(r#"{"model": "gpt-4o"}"#)),
        "gpt-4o"
    );
}

#[test]
fn deployment_model_name_defaults_a_missing_model_to_empty() {
    assert_eq!(
        deployment_model_name(&model_params(r#"{"api_base": "https://x"}"#)),
        ""
    );
    assert_eq!(
        deployment_model_name(&model_params(r#"{"model": null}"#)),
        ""
    );
    assert_eq!(deployment_model_name(&model_params(r#"{"model": 5}"#)), "");
}

#[test]
fn deployment_model_name_falls_back_to_the_raw_model() {
    assert_eq!(
        deployment_model_name(&model_params(r#"{"model": "no-such-provider/mystery"}"#)),
        "no-such-provider/mystery"
    );
    assert_eq!(
        deployment_model_name(&model_params(
            r#"{"model": "gpt-4o", "custom_llm_provider": "my-provider"}"#
        )),
        "gpt-4o"
    );
}

#[test]
fn deployment_model_name_honours_a_declared_provider() {
    assert_eq!(
        deployment_model_name(&model_params(
            r#"{"model": "gpt-4o", "custom_llm_provider": "openai"}"#
        )),
        "gpt-4o"
    );
    assert_eq!(
        deployment_model_name(&model_params(
            r#"{"model": "openai/gpt-4o", "custom_llm_provider": "openai"}"#
        )),
        "gpt-4o"
    );
    assert_eq!(
        deployment_model_name(&model_params(
            r#"{"model": "openai/gpt-4o", "custom_llm_provider": "azure"}"#
        )),
        "openai/gpt-4o"
    );
}

#[test]
fn models_served_by_group_reads_the_fixture_group_and_its_alias() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    let served = models_served_by_group(&queries.lookup, "chat").unwrap();
    assert_eq!(served, BTreeSet::from(["gpt-4o".to_owned()]));
    let aliased = models_served_by_group(&queries.lookup, "chat-alias").unwrap();
    assert_eq!(aliased, served);
    let unknown = models_served_by_group(&queries.lookup, "no-such-group").unwrap();
    assert!(unknown.is_empty());
}

#[test]
fn models_served_by_group_answers_nothing_for_a_group_whose_deployment_was_skipped() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    // set_model_list skips a deployment whose params fail to build, so this group has no row to resolve
    let served = models_served_by_group(&queries.lookup, "broken").unwrap();
    assert!(served.is_empty());
}

#[test]
fn models_served_by_group_answers_the_resolved_model_of_its_rows() {
    assert_eq!(
        served(Some("openai/gpt-4o")),
        BTreeSet::from(["gpt-4o".to_owned()])
    );
    assert_eq!(
        served(Some("anthropic/claude-3-5-sonnet")),
        BTreeSet::from(["claude-3-5-sonnet".to_owned()])
    );
    assert_eq!(served(None), BTreeSet::from([String::new()]));
}

#[test]
fn models_served_by_group_propagates_a_lookup_failure() {
    assert!(matches!(
        models_served_by_group(&FailingRouter, "group"),
        Err(LookupError::InvalidRow { index: 0 })
    ));
}
