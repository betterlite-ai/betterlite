use super::{Python, ROW, build, router};

#[test]
fn catalog_shared_indexes() {
    Python::initialize();
    Python::attach(|py| {
        let handle = router(py);
        let native = handle.borrow();
        let shared = native.endpoints.source.current().unwrap();
        let mut catalog = build(&native, "{}").unwrap();
        let start = shared.indexes_snapshot();
        let changes = r#"[["model_group_alias",{"nick":"os.environ/BLUE"}],["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"priority","model_priorities":{"red":1}}]]]"#;
        catalog.update_settings(changes).unwrap();
        let configured = shared.indexes_snapshot();
        assert!(start.aliases.is_empty());
        assert!(start.routing_groups.callable_group("pool").is_none());
        let target = configured.alias_targets();
        assert_eq!(
            target.get("nick").map(String::as_str),
            Some("os.environ/BLUE")
        );
        let applied = shared.applied_settings();
        let aliases = applied.model_group_alias.as_ref().unwrap();
        assert_eq!(aliases.get("nick").unwrap().model, "os.environ/BLUE");
        let shadow = ROW.replace("blue", "pool");
        catalog.add_deployment(&shadow).unwrap();
        let updated = shared.indexes_snapshot();
        assert!(configured.routing_groups.is_priority_group("pool"));
        assert!(updated.routing_groups.callable_group("pool").is_none());
        let invalid = r#"[["routing_strategy","least-busy"]]"#;
        catalog.update_settings(invalid).unwrap_err();
        catalog.delete_deployment(r#""b""#).unwrap();
        let restored = shared.indexes_snapshot();
        assert!(restored.routing_groups.is_priority_group("pool"));
    });
}

#[test]
fn catalog_alias_refresh() {
    Python::initialize();
    Python::attach(|py| {
        let handle = router(py);
        let shared = handle.borrow().endpoints.source.current().unwrap();
        let mut catalog = build(&handle.borrow(), "{}").unwrap();
        let group = r#"[["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"simple-shuffle"}]]]"#;
        catalog.update_settings(group).unwrap();
        let alias = r#"[["model_group_alias",{"pool":"red"}],["enable_tag_filtering",true],["tag_routing_prefix","route:"],["enable_weighted_failover",true]]"#;
        catalog.update_settings(alias).unwrap();
        let state = shared.applied_settings();
        assert_eq!(state.enable_weighted_failover, Some(true));
        assert_eq!(state.enable_tag_filtering, Some(true));
        assert_eq!(state.tag_routing_prefix.as_deref(), Some("route:"));
        let before = shared.indexes_snapshot();
        assert!(before.routing_groups.callable_group("pool").is_none());
        catalog
            .update_settings(r#"[["model_group_alias",null]]"#)
            .unwrap();
        let after = shared.indexes_snapshot();
        assert!(after.aliases.is_empty());
        assert!(after.routing_groups.callable_group("pool").is_some());
        let snapshot = shared.catalog_snapshot();
        let queries = shared.catalog_queries(&snapshot, &after);
        let members = queries.lookup.get_model_list(Some("pool"), None).unwrap();
        assert_eq!(members.first().unwrap().id(), Some("a"));
    });
}
