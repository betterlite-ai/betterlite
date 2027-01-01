#![cfg(test)]

use super::{Error, PreviewError, route_probe, router_preview_validation::MAX_BYTES};
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

const ASK: &str = r#"{"messages":[{"role":"user","content":" hi "}]}"#;
#[rstest]
#[case::prompt(r#""prompt":" hi ""#, ASK)]
#[case::turn(
    r#""messages":[{"role":"user","content":" hi "}],"system":null,"tools":null"#,
    ASK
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
    let wire: JsonObject = serde_json::from_str(expected).unwrap();
    assert_eq!(request.body, wire);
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
#[case::system(r#""prompt":"hi","system":false"#)]
#[case::tools(r#""prompt":"hi","tools":[123]"#)]
fn auto_router_preview_boundaries(#[case] fields: &str) {
    let body = format!(r#"{{"complexity_router_config":{{}},{fields}}}"#);
    let error = route_probe(body.as_bytes()).unwrap_err();
    assert!(matches!(error, Error::Invalid(PreviewError::Body(_))));
}

mod limits {
    use super::{Error, MAX_BYTES, PreviewError, route_probe};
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
        let error = route_probe(&body).unwrap_err();
        assert!(matches!(error, Error::Invalid(PreviewError::TooLarge)));
        let secret = route_probe(br#"{"prompt":"hi","complexity_router_config":{"tiers":{"SIMPLE":{"model_name":"small","litellm_params":{"api_key":"sentinel"}}}}}"#).unwrap();
        assert!(!format!("{secret:?}").contains("sentinel"));
        route_probe(br#"{"prompt":"hi"}"#).unwrap_err();
        let incomplete =
            br#"{"prompt":"hi","complexity_router_config":{"semantic_keyword_matching":true}}"#;
        route_probe(incomplete).unwrap_err();
    }
}
mod plugins {
    use super::{Error, PreviewError, route_probe, rstest};
    #[rstest]
    #[case::plugins("plugins", "[]")]
    #[case::classifier("classifier_plugin", "{}")]
    fn auto_router_preview_boundaries(#[case] field: &str, #[case] value: &str) {
        let body = format!(r#"{{"prompt":"hi","complexity_router_config":{{"{field}":{value}}}}}"#);
        let error = route_probe(body.as_bytes()).unwrap_err();
        assert!(matches!(error, Error::Invalid(PreviewError::Plugin(name)) if name == field));
    }
}

mod saved {
    use super::super::saved::resolve;
    use super::{Error, route_probe, rstest};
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
        if let Err(refusal) = result {
            if let Error::Invalid(error) = refusal {
                assert_eq!(error.rejection().status.as_u16(), status);
            } else {
                assert!(matches!(
                    (refusal, status),
                    (Error::Foreign, 403) | (Error::WrongKind, 400)
                ));
            }
            return;
        }
        assert_eq!(status, 200);
        let (name, default, config) = if id.is_some() {
            ("stored", "backup", CONFIG)
        } else {
            ("draft", "new", "{}")
        };
        assert_eq!(request.router_name, name);
        assert_eq!(request.default_model.as_deref(), Some(default));
        assert_eq!(serde_json::to_string(&request.config).unwrap(), config);
    }
}
