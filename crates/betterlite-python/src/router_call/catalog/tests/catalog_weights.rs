use super::{LimitDetails, Python, ROW, decode, fixture, rate_limit_message, select_async};

#[test]
fn catalog_fallback_weights() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        catalog.add_deployment(&ROW.replace("blue", "red")).unwrap();
        let settings =
            r#"[["fallbacks",[{"*":["red"]}]],["model_group_alias",{"nick":"missing"}]]"#;
        catalog.update_settings(settings).unwrap();
        let body = r#"{"model":"nick","request_kwargs":{"_router_weights":{"nick":{"a":1},"missing":{"b":1},"red":{"a":1}}}}"#;
        let direct = catalog.available_deployment(py, body).unwrap();
        assert_eq!(direct, catalog.deployment(r#""a""#).unwrap());
        let fallback = select_async(&catalog, body).unwrap();
        assert_eq!(fallback, catalog.deployment(r#""b""#).unwrap());
        let groups = r#"[["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"usage-based-routing"}]]]"#;
        catalog.update_settings(groups).unwrap();
        assert_eq!(select_async(&catalog, body).unwrap(), fallback);
        let excluded =
            r#"{"model":"nick","request_kwargs":{"_excluded_deployment_ids":["a","b"]}}"#;
        let error = select_async(&catalog, excluded).unwrap_err();
        let details: LimitDetails = decode(&rate_limit_message(py, &error)).unwrap();
        assert_eq!(details.0, "red");
        assert_eq!(details.4, ["a", "b"]);
        let chain = r#"[["fallbacks",[]],["routing_groups",[]],["model_group_alias",{"nick":"red","red":"missing"}]]"#;
        catalog.update_settings(chain).unwrap();
        assert_eq!(catalog.available_deployment(py, body).unwrap(), fallback);
        assert_eq!(select_async(&catalog, body).unwrap(), direct);
        let mapped = r#"{"model":"nick","model_alias_map":{"red":"green"},"request_kwargs":{"_router_weights":{"red":{"a":1},"missing":{"b":1},"green":{"a":1}}}}"#;
        assert_eq!(catalog.available_deployment(py, mapped).unwrap(), direct);
        assert_eq!(select_async(&catalog, mapped).unwrap(), direct);
    });
}

#[test]
fn catalog_alias_weights() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let first = catalog.deployment(r#""a""#).unwrap();
        let second = catalog.add_deployment(&ROW.replace("blue", "red")).unwrap();
        let green = ROW.replace("blue", "green").replace(r#""b""#, r#""c""#);
        catalog.add_deployment(&green).unwrap();
        let aliases = r#"[["model_group_alias",{"nick":"red"}]]"#;
        catalog.update_settings(aliases).unwrap();
        let mapped = r#"{"model":"nick","model_alias_map":{"red":"green"},"request_kwargs":{"_router_weights":{"red":{"a":1},"green":{"b":1}}}}"#;
        assert_eq!(catalog.available_deployment(py, mapped).unwrap(), second);
        assert_eq!(select_async(&catalog, mapped).unwrap(), first);
        let empty = r#"{"model":"nick","model_alias_map":{"red":"green"},"request_kwargs":{"_excluded_deployment_ids":["a","b"]}}"#;
        let exhausted = catalog.available_deployment(py, empty).unwrap_err();
        let cooldown: LimitDetails = decode(&rate_limit_message(py, &exhausted)).unwrap();
        assert_eq!(cooldown.0, "green");
        assert_eq!(cooldown.4, ["c"]);
    });
}
