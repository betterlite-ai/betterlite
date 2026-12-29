use super::{
    LimitDetails, NativeRouterCatalog, Python, ROW, decode, fixture, rate_limit_message,
    select_async,
};

#[test]
fn catalog_alias_order() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let ordered = r#"[["model_group_alias",[["zeta","red"],["alpha",{"model":"red","hidden":false}]]],["tag_routing_prefix","os.environ/BLUE:"]]"#;
        catalog.update_settings(ordered).unwrap();
        let names = catalog.model_names("null").unwrap();
        assert_eq!(names, r#"["zeta","alpha","red"]"#);
        let invalid = r#"[["tag_routing_prefix",7]]"#;
        catalog.update_settings(invalid).unwrap_err();
        let applied = catalog.target.data.live.router.applied_settings();
        let prefix = applied.tag_routing_prefix.as_deref();
        assert_eq!(prefix, Some("os.environ/BLUE:"));
        let clear = r#"[["tag_routing_prefix",null],["model_group_alias",[["alpha","red"],["zeta","red"]]]]"#;
        catalog.update_settings(clear).unwrap();
        let reset = catalog.target.data.live.router.applied_settings();
        assert_eq!(reset.tag_routing_prefix.as_deref(), Some(""));
        let reordered = catalog.model_names("null").unwrap();
        assert_eq!(reordered, r#"["alpha","zeta","red"]"#);
    });
}

#[test]
fn catalog_admin_name() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let private = r#"{"model_name":"blue","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"c","team_id":"team","team_public_model_name":"public"}}"#;
        let row = catalog.add_deployment(private).unwrap();
        let missing = r#"{"model":"public","request_kwargs":{"metadata":{"user_api_key_auth":{"user_role":"proxy_admin"}}}}"#;
        assert_eq!(catalog.available_deployment(py, missing).unwrap(), row);
        let error = select_async(&catalog, missing).unwrap_err();
        assert!(error.to_string().contains("RouterRateLimitError"));
        let named = missing.replace(r#""metadata""#, r#""model":"public","metadata""#);
        assert_eq!(select_async(&catalog, &named).unwrap(), row);
    });
}

pub(super) fn assert_mapped(
    py: Python<'_>,
    catalog: &mut NativeRouterCatalog,
    body: &str,
    direct: &str,
    fallback: &str,
) {
    let chain = r#"[["fallbacks",[]],["routing_groups",[]],["model_group_alias",{"nick":"red","red":"missing"}]]"#;
    catalog.update_settings(chain).unwrap();
    assert_eq!(catalog.available_deployment(py, body).unwrap(), fallback);
    assert_eq!(select_async(catalog, body).unwrap(), direct);
    let aliases = r#"[["model_group_alias",{"nick":"red"}]]"#;
    catalog.update_settings(aliases).unwrap();
    let green = ROW.replace("blue", "green").replace(r#""b""#, r#""c""#);
    catalog.add_deployment(&green).unwrap();
    let mapped = r#"{"model":"nick","model_alias_map":{"red":"green"},"request_kwargs":{"_router_weights":{"red":{"a":1},"green":{"b":1}}}}"#;
    assert_eq!(catalog.available_deployment(py, mapped).unwrap(), fallback);
    assert_eq!(select_async(catalog, mapped).unwrap(), direct);
    let empty = r#"{"model":"nick","model_alias_map":{"red":"green"},"request_kwargs":{"_excluded_deployment_ids":["a","b"]}}"#;
    let exhausted = catalog.available_deployment(py, empty).unwrap_err();
    let cooldown: LimitDetails = decode(&rate_limit_message(py, &exhausted)).unwrap();
    assert_eq!(cooldown.0, "green");
    assert_eq!(cooldown.4, ["c"]);
}
