use super::{
    LimitDetails, NativeRouterCatalog, Python, ROW, Selection, decode, fixture, rate_limit_message,
    select_async,
};
use rstest::rstest;

pub(super) fn assert_global(py: Python<'_>, catalog: &mut NativeRouterCatalog) {
    catalog
        .update_settings(r#"[["model_group_alias",{"nick":"red"}]]"#)
        .unwrap();
    let green = ROW.replace("blue", "green").replace(r#""b""#, r#""c""#);
    catalog.add_deployment(&green).unwrap();
    let mapped = r#"{"model":"nick","model_alias_map":{"red":"green"},"request_kwargs":{"_router_weights":{"red":{"a":1},"green":{"b":1}}}}"#;
    assert_eq!(
        catalog.available_deployment(py, mapped).unwrap(),
        catalog.deployment(r#""b""#).unwrap()
    );
    assert_eq!(
        select_async(catalog, mapped).unwrap(),
        catalog.deployment(r#""a""#).unwrap()
    );
    let empty = mapped.replace(
        r#""_router_weights""#,
        r#""_excluded_deployment_ids":["a","b"],"_router_weights""#,
    );
    let exhausted = catalog.available_deployment(py, &empty).unwrap_err();
    let cooldown: LimitDetails = decode(&rate_limit_message(py, &exhausted)).unwrap();
    assert_eq!(cooldown.0, "green");
    assert_eq!(cooldown.4, ["c"]);
}

#[test]
fn catalog_mixed_grants() {
    let request = r#"{"model":"red","request_kwargs":{"metadata":{"user_api_key_auth":{"models":["staff",7,"free"],"team_models":[true,"other"]}}}}"#;
    let input: Selection = decode(request).unwrap();
    let options = input.request_kwargs.unwrap();
    let grants = options.grants("metadata").unwrap();
    assert_eq!(grants.models, ["staff", "free"]);
    assert_eq!(grants.team_models, ["other"]);
    assert!(options.grants("litellm_metadata").is_none());
}

#[rstest]
#[case::top(r#""model":"public""#)]
#[case::group(r#""metadata":{"model_group":"public"}"#)]
#[case::internal(r#""model":"blue""#)]
fn catalog_team_name(#[case] source: &str) {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let team = ROW.replace(
            r#""id":"b""#,
            r#""id":"b","team_id":"team","team_public_model_name":"public""#,
        );
        let row = catalog.add_deployment(&team).unwrap();
        let admin = r#""litellm_metadata":{"user_api_key_auth":{"user_role":"proxy_admin"}}"#;
        let body = format!(r#"{{"model":"public","request_kwargs":{{{admin},{source}}}}}"#);
        assert_eq!(select_async(&catalog, &body).unwrap(), row);
        let missing = format!(r#"{{"model":"public","request_kwargs":{{{admin}}}}}"#);
        assert_eq!(catalog.available_deployment(py, &missing).unwrap(), row);
        let error = select_async(&catalog, &missing).unwrap_err();
        let details: LimitDetails = decode(&rate_limit_message(py, &error)).unwrap();
        assert_eq!(details.0, "public");
    });
}

#[test]
fn catalog_ordered_aliases() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let changes = r#"[["model_group_alias",[["zeta","red"],["alpha",{"model":"red","hidden":false}]]],["tag_routing_prefix","os.environ/BLUE:"]]"#;
        catalog.update_settings(changes).unwrap();
        let shared = &catalog.target.data.live.router;
        let applied = shared.applied_settings();
        assert_eq!(
            applied.tag_routing_prefix.as_deref(),
            Some("os.environ/BLUE:")
        );
        let indexes = shared.indexes_snapshot();
        let names: Vec<_> = indexes.aliases.keys().map(String::as_str).collect();
        assert_eq!(names, ["zeta", "alpha"]);
        assert_eq!(
            catalog.model_names("null").unwrap(),
            r#"["zeta","alpha","red"]"#
        );
        let clear = r#"[["tag_routing_prefix",null],["model_group_alias",[["alpha","red"],["zeta","red"]]]]"#;
        catalog.update_settings(clear).unwrap();
        let reset = catalog.target.data.live.router.applied_settings();
        assert_eq!(reset.tag_routing_prefix.as_deref(), Some(""));
        assert_eq!(
            catalog.model_names("null").unwrap(),
            r#"["alpha","zeta","red"]"#
        );
    });
}
