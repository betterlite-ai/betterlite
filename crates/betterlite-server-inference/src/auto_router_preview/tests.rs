#![cfg(test)]

use super::{MAX_BYTES, PreviewError, route_probe};
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

#[rstest]
#[case::prompt(
    r#""prompt":" hi ""#,
    r#"{"messages":[{"role":"user","content":" hi "}]}"#
)]
#[case::turn(
    r#""messages":[{"role":"user","content":" hi "}],"system":null,"tools":null"#,
    r#"{"messages":[{"role":"user","content":" hi "}]}"#
)]
#[case::blocks(r#""messages":[{"role":"other","content":[{}],"extra":true},{"role":"assistant","content":null}],"tools":[],"system":[{"text":"s"}]"#, r#"{"messages":[{"role":"other","content":[{}],"extra":true},{"role":"assistant","content":null}],"tools":[],"system":[{"text":"s"}]}"#)]
#[case::missing_content(
    r#""messages":[{"role":"assistant"}],"system":"s""#,
    r#"{"messages":[{"role":"assistant"}],"system":"s"}"#
)]
fn auto_router_preview_behaviors(#[case] fields: &str, #[case] expected: &str) {
    let body = format!(r#"{{"complexity_router_config":{{}},{fields}}}"#);
    let request = route_probe(body.as_bytes()).unwrap();
    assert_eq!(request.router_name, "auto_router_routing_test");
    assert_eq!(
        request.body,
        serde_json::from_str::<JsonObject>(expected).unwrap()
    );
}

#[rstest]
#[case::both(r#""prompt":"hi","messages":[{"role":"user"}]"#)]
#[case::neither(r#""prompt":null"#)]
#[case::blank(r#""prompt":"  ""#)]
#[case::empty(r#""messages":[]"#)]
#[case::missing_role(r#""messages":[{}]"#)]
#[case::blank_role(r#""messages":[{"role":"user"},{"role":" "}]"#)]
#[case::role_type(r#""messages":[{"role":1}]"#)]
#[case::content(r#""messages":[{"role":"user","content":{}}]"#)]
#[case::empty_id(r#""prompt":"hi","saved_model_id":"""#)]
#[case::system(r#""prompt":"hi","system":false"#)]
#[case::tools(r#""prompt":"hi","tools":[123]"#)]
fn auto_router_preview_boundaries(#[case] fields: &str) {
    let body = format!(r#"{{"complexity_router_config":{{}},{fields}}}"#);
    let error = route_probe(body.as_bytes()).unwrap_err();
    assert_eq!(error.rejection().status.as_u16(), 422);
    assert!(matches!(error, PreviewError::Body(_)));
}

mod limits {
    use super::{MAX_BYTES, PreviewError, route_probe};
    #[test]
    fn auto_router_preview_boundaries() {
        let mut body = br#"{"prompt":"hi","complexity_router_config":{}}"#.to_vec();
        body.resize(MAX_BYTES, b' ');
        route_probe(&body).unwrap();
        let custom = route_probe(br#"{"prompt":"q","router_name":"","team_id":"t","default_model":"m","saved_model_id":"id","complexity_router_config":{"plugins":null}}"#).unwrap();
        assert_eq!(custom.router_name, "");
        assert_eq!(custom.default_model.as_deref(), Some("m"));
        assert_eq!(custom.saved_model_id.as_deref(), Some("id"));
        assert_eq!(custom.team_id.as_deref(), Some("t"));
        assert!(custom.config.is_empty());
        body.push(b' ');
        assert!(matches!(route_probe(&body), Err(PreviewError::TooLarge)));
        route_probe(br#"{"prompt":"hi"}"#).unwrap_err();
        route_probe(
            br#"{"prompt":"hi","complexity_router_config":{"semantic_keyword_matching":true}}"#,
        )
        .unwrap_err();
    }
}
mod plugins {
    use super::{PreviewError, route_probe, rstest};
    #[rstest]
    #[case::plugins("plugins", "[]")]
    #[case::classifier("classifier_plugin", "{}")]
    fn auto_router_preview_boundaries(#[case] field: &str, #[case] value: &str) {
        let body = format!(r#"{{"prompt":"hi","complexity_router_config":{{"{field}":{value}}}}}"#);
        let error = route_probe(body.as_bytes()).unwrap_err();
        assert!(matches!(error, PreviewError::Plugin(name) if name == field));
    }
}

mod saved {
    use super::{route_probe, rstest};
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

    const ROUTER: &str = "auto_router/complexity_router";
    const VALID: &str = r#"{"id":"id","team_id":"t","team_public_model_name":"allowed"}"#;
    const FOREIGN: &str = r#"{"id":"id","team_id":"b","team_public_model_name":"allowed"}"#;
    const ADMIN: &str = r#"{"user_role":"proxy_admin"}"#;
    const USER: &str = r#"{"user_role":"internal_user","models":["allowed"]}"#;
    const CONFIG: &str = r#"{"tiers":{"SIMPLE":"saved"}}"#;

    fn saved_router(info: &str, model: &str) -> DeploymentSpec {
        let mut row = deployment("stored", model).unwrap();
        row.model_info = serde_json::from_str(info).unwrap();
        let settings = r#"{"complexity_router_config":{"tiers":{"SIMPLE":"saved"}},"complexity_router_default_model":"backup"}"#;
        row.litellm_params
            .extend(serde_json::from_str::<super::JsonObject>(settings).unwrap());
        row
    }

    #[rstest]
    #[case::inline(None, VALID, ROUTER, USER, 200)]
    #[case::public_name(Some("id"), VALID, ROUTER, USER, 200)]
    #[case::missing(Some("other"), VALID, ROUTER, ADMIN, 404)]
    #[case::blocked(Some("id"), r#"{"id":"id","blocked":true}"#, ROUTER, ADMIN, 404)]
    #[case::foreign(Some("id"), FOREIGN, ROUTER, USER, 403)]
    #[case::proxy(Some("id"), FOREIGN, ROUTER, ADMIN, 200)]
    #[case::denied(Some("id"), r#"{"id":"id","team_id":"t"}"#, ROUTER, USER, 403)]
    #[case::no_config(Some("generated-id"), VALID, ROUTER, ADMIN, 400)]
    #[case::wrong_kind(Some("id"), VALID, "openai/gpt-4o", USER, 400)]
    #[tokio::test]
    async fn auto_router_preview_boundaries(
        #[case] id: Option<&str>,
        #[case] info: &str,
        #[case] model: &str,
        #[case] actor: &str,
        #[case] status: u16,
    ) {
        let key = caller(&serde_json::from_str(actor).unwrap()).unwrap();
        let source = MemberCatalog {
            catalog: &catalog(vec![
                saved_router(info, model),
                deployment("allowed", ROUTER).unwrap(),
            ]),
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
        let result =
            Box::pin(request.resolve(&key, &source, &model_context(&BTreeMap::new()), &deps)).await;
        if status != 200 {
            assert_eq!(result.unwrap_err().rejection().status.as_u16(), status);
            return;
        }
        result.unwrap();
        if id.is_some() {
            assert_eq!(request.router_name, "stored");
            assert_eq!(request.default_model.as_deref(), Some("backup"));
            assert_eq!(serde_json::to_string(&request.config).unwrap(), CONFIG);
        } else {
            assert_eq!(request.router_name, "draft");
            assert_eq!(request.default_model.as_deref(), Some("new"));
            assert!(request.config.is_empty());
        }
    }
}

mod decision {
    use super::{route_probe, rstest};
    use betterlite_core::api::request_principal_metadata::PrincipalFacts;
    use betterlite_router::{
        automatic_router_pipeline::complexity::ComplexityPorts,
        complexity_pipeline::fixtures::scenario::{Scenario, claims},
        complexity_scoring::decision::SavingsBaseline,
        pre_routing_registry::support::load,
    };
    use std::future::ready;

    #[rstest]
    #[case::simple(None, "small", true)]
    #[case::unhealthy(Some("small"), "middle", false)]
    #[tokio::test]
    async fn auto_router_preview_behaviors(
        #[case] unhealthy: Option<&str>,
        #[case] model: &str,
        #[case] configured: bool,
    ) {
        let snapshot = load(r#"{"model_list":[{"model_name":"tiered","litellm_params":{"model":"auto_router/complexity_router","complexity_router_config":{"tiers":{"SIMPLE":"small","MEDIUM":"middle"}}},"model_info":{"id":"complexity"}}]}"#).unwrap();
        let strategy = &snapshot.strategies.complexity.entries["tiered"][0].strategy;
        let scene = Scenario {
            unhealthy: unhealthy.map(str::to_owned),
            ..Scenario::default()
        };
        let ports = ComplexityPorts {
            deployments: &snapshot.catalog,
            model_info: &scene,
            counter: &scene,
            vision: &scene,
            eligibility: &scene,
            claims: &claims().unwrap(),
            pins: &scene,
            semantic: None,
            cache_cost: None,
            savings_baseline: Some(SavingsBaseline {
                model: "baseline",
                deployment_id: None,
            }),
        };
        let request = route_probe(br#"{"prompt":"hello","router_name":"tiered","complexity_router_config":{"tiers":{"SIMPLE":"small","MEDIUM":"middle"}}}"#).unwrap();
        let visible = ready(Ok(vec!["small".to_owned()]));
        let result =
            Box::pin(request.preview(strategy, ports, &PrincipalFacts::default(), visible))
                .await
                .unwrap();
        assert_eq!(result.routed_model, model);
        assert_eq!(result.routed_model_configured, configured);
        let decision = result.routing_decision;
        assert!(!decision.contains_key("savings_baseline_model"));
    }
}
