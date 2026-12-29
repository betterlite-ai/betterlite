#[tokio::test]
async fn cleanup_removes_openapi_tools_by_prefix_and_owned_mapping_rows() {
    use super::registration::OpenApiRegistration as _;
    let fixture = test_fixture();
    let mut subject = server(
        r#"{"server_id":"srv-1","name":"Server One","transport":"http","url":"https://api.test","alias":"Prefix One"}"#,
    );
    subject.fields.spec_path = Some(corpus("petstore.json"));
    fixture.put_db_server(subject.clone()).await;
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    assert!(mutator.register_openapi_tools(&subject).await.unwrap());
    assert!(fixture.tools.tools().contains("Prefix_One-listpets"));
    fixture
        .tools
        .seed_tools(&["Prefix_One-extra", "Prefix_One", "Other-echo"]);
    fixture.owners.write().unwrap().mapping.extend([
        (String::from("echo"), String::from("Prefix One")),
        (String::from("Prefix_One-echo"), String::from("Prefix One")),
        (String::from("bare"), String::from("Prefix_One")),
        (String::from("named"), String::from("Server One")),
        (String::from("other"), String::from("Other")),
    ]);
    mutator.cleanup_tool_routing_artifacts(&subject);
    assert_eq!(
        fixture.tools.tools(),
        BTreeSet::from_iter(strings(&["Prefix_One-extra", "Prefix_One", "Other-echo"]))
    );
    assert_eq!(fixture.caches.invalidated(), strings(&["srv-1"]));
    let mapping = fixture.owners.read().unwrap().mapping.clone();
    assert_eq!(
        mapping.keys().cloned().collect::<Vec<String>>(),
        strings(&["other"])
    );
}

#[tokio::test]
async fn cleanup_skips_unregister_without_spec_path() {
    let fixture = test_fixture();
    let subject = server(
        r#"{"server_id":"srv-1","name":"Server One","transport":"http","alias":"Prefix One"}"#,
    );
    fixture.tools.seed_tools(&["Prefix_One-echo"]);
    {
        let mut owners = fixture.owners.write().unwrap();
        owners
            .mapping
            .insert(String::from("echo"), String::from("Prefix One"))
    };
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.cleanup_tool_routing_artifacts(&subject);
    assert_eq!(
        fixture.tools.tools(),
        BTreeSet::from(["Prefix_One-echo".to_owned()])
    );
    assert!(fixture.owners.read().unwrap().mapping.is_empty());
    assert_eq!(fixture.caches.invalidated(), strings(&["srv-1"]));
}

#[tokio::test]
async fn cleanup_skips_unregister_without_a_prefix() {
    let fixture = test_fixture();
    let mut subject =
        server(r#"{"server_id":"tmp","name":"tmp","transport":"http","spec_path":"/spec.json"}"#);
    subject.fields.server_id = String::new();
    subject.fields.name = String::new();
    fixture.tools.seed_tools(&["anything"]);
    {
        let mut owners = fixture.owners.write().unwrap();
        owners.mapping.insert(String::from("blank"), String::new());
        owners
            .mapping
            .insert(String::from("echo"), String::from("Some Server"))
    };
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    mutator.cleanup_tool_routing_artifacts(&subject);
    assert_eq!(
        fixture.tools.tools(),
        BTreeSet::from(["anything".to_owned()])
    );
    assert_eq!(fixture.owners.read().unwrap().mapping.len(), 2);
    assert_eq!(fixture.caches.invalidated(), strings(&[""]));
}

#[tokio::test]
async fn cleanup_owned_mapping_values_lists_prefixes_and_name() {
    let fixture = test_fixture();
    let subject = server(
        r#"{"server_id":"srv-1","name":"My Server","transport":"http","alias":"Alias One","short_prefix":"abC"}"#,
    );
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    let owned = mutator.owned_mapping_values(&subject);
    let computed = compute_short_server_prefix("srv-1", 0).unwrap();
    let expected: BTreeSet<String> = [
        String::from("Alias_One"),
        String::from("abC"),
        computed,
        String::from("srv-1"),
        String::from("My_Server"),
    ]
    .into_iter()
    .collect();
    assert_eq!(owned, expected);
}

use super::cleanup::server_names;
use super::ports::StagedTools;

#[tokio::test]
async fn removal_preserves_listing() {
    let fixture = test_fixture();
    let registry = &fixture.tools.registry;
    fixture.tools.seed_tools(&["shared-listpetsfull", "other"]);
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    let mut writer = row(PLAIN_ROW);
    writer.alias = Some("shared".to_owned());
    writer.spec_path = Some(corpus("petstore.json"));
    mutator.add(&writer).await.unwrap();
    assert!(registry.get_tool("shared-listpets").is_some());
    mutator.remove(&writer).await;
    fixture.settle().await;
    let listed: Vec<_> = registry
        .list_tools(None)
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(listed, strings(&["shared-listpetsfull", "other"]));
}

#[tokio::test]
async fn discovery_precedes_route_replay() {
    let fixture = test_fixture();
    fixture
        .put_config_server(server(
            r#"{"server_id":"z","name":"zulu","alias":"zulu","transport":"http"}"#,
        ))
        .await;
    fixture
        .put_config_server(server(
            r#"{"server_id":"a","name":"alpha","alias":"alpha","transport":"http"}"#,
        ))
        .await;
    let live = fixture.registry.read().await;
    let tools = ToolRegistry::default();
    let mut registrations = Registrations::default();
    let specs = StagedTools::from([
        ("z".to_owned(), operation_handler("zulu", "read")),
        ("a".to_owned(), operation_handler("alpha", "read")),
    ]);
    let mut owners = ToolOwners::default();
    let config = ToolChange::Configure(specs, server_names(&live, &fixture.prefixes));
    registrations.publish(config, &tools, &mut owners);
    assert_eq!(owners.mapping["read"], "alpha");
    owners.mapping.insert("read".to_owned(), "zulu".to_owned());
    let reload = || ToolChange::Reload(StagedTools::new(), server_names(&live, &fixture.prefixes));
    registrations.publish(reload(), &tools, &mut owners);
    assert_eq!(owners.mapping["read"], "zulu");
    owners.mapping.clear();
    registrations.publish(reload(), &tools, &mut owners);
    assert_eq!(owners.mapping["read"], "alpha");
}

#[tokio::test]
async fn retired_operation_loses_routes() {
    let fixture = test_fixture();
    fixture
        .put_db_server(server(
            r#"{"server_id":"row","name":"docs","alias":"docs","transport":"http"}"#,
        ))
        .await;
    let live = fixture.registry.read().await;
    let mut registrations = Registrations::default();
    let tools = ToolRegistry::default();
    let mut owners = ToolOwners::default();
    owners.mapping.insert("read".to_owned(), "old".to_owned());
    let row_tools = operation_handler("docs", "read");
    let install = |spec| {
        ToolChange::Install(
            "row".to_owned(),
            spec,
            server_names(&live, &fixture.prefixes),
        )
    };
    registrations.publish(install(row_tools), &tools, &mut owners);
    assert_eq!(owners.mapping["read"], "docs");
    assert_eq!(owners.mapping["docs-read"], "docs");
    owners
        .mapping
        .insert("read".to_owned(), "remote".to_owned());
    registrations.publish(install(ServerTools::default()), &tools, &mut owners);
    assert_eq!(owners.mapping["read"], "remote");
    assert!(!owners.mapping.contains_key("docs-read"));
}

fn operation_handler(owner: &str, bare: &str) -> ServerTools {
    let name = format!("{owner}-{bare}");
    let tool = LocalTool {
        name: name.clone(),
        description: owner.to_owned(),
        input_schema: Object::new(),
        handler: Arc::new(Uncalled),
    };
    ServerTools::from([(name, Arc::new(tool))])
}

#[tokio::test]
async fn replacement_ids_replay_routes() {
    let fixture = test_fixture();
    let mut live = fixture.registry.write().await;
    let mut registrations = Registrations::default();
    let tools = ToolRegistry::default();
    let mut owners = ToolOwners::default();
    let mut replace = |archive: &str, foo: &str, reverse: bool| {
        let mut archive_row =
            server(r#"{"server_id":"a","alias":"archive","name":"archive","transport":"http"}"#);
        let mut foo_row =
            server(r#"{"server_id":"f","alias":"foo","name":"foo","transport":"http"}"#);
        archive_row.fields.server_id = archive.to_owned();
        foo_row.fields.server_id = foo.to_owned();
        let mut rows = [
            (archive_row, operation_handler("archive", "foo-read")),
            (foo_row, operation_handler("foo", "read")),
        ];
        if reverse {
            rows.reverse();
        }
        let (servers, specs) = rows
            .into_iter()
            .map(|(record, spec)| {
                let id = record.fields.server_id.clone();
                ((id.clone(), record), (id, spec))
            })
            .unzip();
        live.db_servers = servers;
        let change = ToolChange::Reload(specs, server_names(&live, &fixture.prefixes));
        registrations.publish(change, &tools, &mut owners);
        let installed = tools.get_tool("foo-read").unwrap();
        assert_eq!(installed.name, "foo-read");
        assert_eq!(installed.description, owners.mapping["foo-read"]);
        installed.description
    };
    assert_eq!(replace("a1", "f1", false), "foo");
    assert_eq!(replace("a1", "f1", true), "foo");
    assert_eq!(replace("a2", "f2", true), "archive");
}

#[tokio::test]
async fn unshadow_keeps_discovery() {
    let fixture = test_fixture();
    fixture
        .put_config_server(server(
            r#"{"server_id":"id","name":"Manual Pages","alias":"docs","transport":"http"}"#,
        ))
        .await;
    let remote =
        server(r#"{"server_id":"other","name":"remote","alias":"remote","transport":"http"}"#);
    fixture.put_config_server(remote).await;
    let mut live = fixture.registry.write().await;
    let mut registrations = Registrations::default();
    let tools = ToolRegistry::default();
    let mut owners = ToolOwners {
        mapping: BTreeMap::from([("read".to_owned(), "remote".to_owned())]),
    };
    let specs = StagedTools::from([("id".to_owned(), operation_handler("docs", "read"))]);
    let config = ToolChange::Configure(specs, server_names(&live, &fixture.prefixes));
    let reload = |state: &ServerRegistry| {
        ToolChange::Reload(StagedTools::new(), server_names(state, &fixture.prefixes))
    };
    registrations.publish(config, &tools, &mut owners);
    assert_eq!(owners.mapping["read"], "docs");
    owners
        .mapping
        .insert("index".to_owned(), "Manual Pages".to_owned());
    let override_row =
        server(r#"{"server_id":"id","name":"shadow","alias":"shadow","transport":"http"}"#);
    live.db_servers.insert("id".to_owned(), override_row);
    registrations.publish(reload(&live), &tools, &mut owners);
    assert!(!owners.mapping.contains_key("read"));
    assert!(!owners.mapping.contains_key("index"));
    owners
        .mapping
        .insert("read".to_owned(), "remote".to_owned());
    live.db_servers.clear();
    registrations.publish(reload(&live), &tools, &mut owners);
    assert_eq!(owners.mapping["read"], "remote");
    assert_eq!(owners.mapping["docs-read"], "docs");
}

#[tokio::test]
async fn no_safe_identifier_hides_tool() {
    let fixture = test_fixture();
    let mut blocker = server(
        r#"{"server_id":"first","name":"shared","alias":"shared","server_name":"writer","transport":"http"}"#,
    );
    blocker.fields.short_prefix = Some(compute_short_server_prefix("writer", 0).unwrap());
    fixture.put_config_server(blocker).await;
    let mut writer = row(PLAIN_ROW);
    writer.server_id = "writer".to_owned();
    writer.alias = Some("shared".to_owned());
    writer.spec_path = Some(corpus("petstore.json"));
    fixture.rows.set(vec![writer]);
    let builder = fixture.builder();
    fixture
        .mutator(&builder)
        .reload_and_prune_owners()
        .await
        .unwrap();
    fixture.settle().await;
    assert!(!fixture.tools.tools().contains("shared-listpets"));
    let owners = fixture.owners.read().unwrap();
    assert!(!owners.mapping.contains_key("shared-listpets"));
    assert!(!owners.mapping.contains_key("listpets"));
}

#[tokio::test]
async fn relabel_preserves_discovery() {
    let fixture = test_fixture();
    fixture
        .put_config_server(server(
            r#"{"server_id":"live","name":"remote","alias":"remote","transport":"http"}"#,
        ))
        .await;
    let mut blocker = row(PLAIN_ROW);
    blocker.alias = Some("bar".to_owned());
    blocker.server_name = Some("foo".to_owned());
    let mut survivor = row(PLAIN_ROW);
    survivor.server_id = "reader".to_owned();
    survivor.alias = Some("foo".to_owned());
    survivor.spec_path = Some(corpus("petstore.json"));
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    fixture.rows.set(vec![blocker, survivor.clone()]);
    mutator.reload().await.unwrap();
    fixture.settle().await;
    {
        let mut owners = fixture.owners.write().unwrap();
        assert_ne!(owners.mapping["foo-listpets"], "foo");
        owners
            .mapping
            .insert("listpets".to_owned(), "remote".to_owned())
    };
    fixture.rows.set(vec![survivor]);
    mutator.reload().await.unwrap();
    fixture.settle().await;
    let owners = fixture.owners.read().unwrap();
    assert_eq!(owners.mapping["foo-listpets"], "foo");
    assert_eq!(owners.mapping["listpets"], "remote");
}

#[tokio::test]
async fn restored_full_name_wins() {
    let fixture = test_fixture();
    let primary =
        server(r#"{"server_id":"first","name":"shared","alias":"shared","transport":"http"}"#);
    let mut secondary = primary.clone();
    secondary.fields.server_id = "second".to_owned();
    fixture.put_config_server(primary).await;
    fixture.put_config_server(secondary).await;
    let mut live = fixture.registry.write().await;
    let mut registrations = Registrations::default();
    let tools = ToolRegistry::default();
    let mut owners = ToolOwners::default();
    let first = operation_handler("shared", "read");
    let second = operation_handler("shared", "read");
    let original = Arc::clone(&second["shared-read"].handler);
    let specs = StagedTools::from([("first".to_owned(), first), ("second".to_owned(), second)]);
    let change = ToolChange::Configure(specs, server_names(&live, &fixture.prefixes));
    registrations.publish(change, &tools, &mut owners);
    let label = owners.mapping["shared-read"].clone();
    assert_ne!(label, "shared");
    let row = server(r#"{"server_id":"second","name":"other","transport":"http"}"#);
    live.db_servers.insert("second".to_owned(), row);
    let reload = |state: &ServerRegistry| {
        ToolChange::Reload(StagedTools::new(), server_names(state, &fixture.prefixes))
    };
    registrations.publish(reload(&live), &tools, &mut owners);
    assert_eq!(owners.mapping["read"], "shared");
    assert_eq!(owners.mapping["shared-read"], "shared");
    let backup = tools.get_tool("shared-read").unwrap();
    assert!(!Arc::ptr_eq(&original, &backup.handler));
    live.db_servers.clear();
    registrations.publish(reload(&live), &tools, &mut owners);
    assert_eq!(owners.mapping["read"], label);
    assert_eq!(owners.mapping["shared-read"], label);
    let restored = tools.get_tool("shared-read").unwrap();
    assert!(Arc::ptr_eq(&original, &restored.handler));
}

#[tokio::test]
async fn reversed_rows_keep_handler() {
    let mut tasks = JoinSet::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new().route(
        "/spec.json",
        get(|| async { r#"{"paths":{"/tool":{"get":{"operationId":"read"}}}}"# }),
    );
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let fixture = test_fixture();
    let builder = fixture.builder();
    let mutator = fixture.mutator(&builder);
    let shared = |id: &str| {
        let mut entry = row(PLAIN_ROW);
        entry.server_id = id.to_owned();
        entry.url = Some(format!("https://{id}.test"));
        entry.alias = Some("shared".to_owned());
        entry.spec_path = Some(format!("http://{address}/spec.json"));
        entry
    };
    let verify = || {
        let held = fixture.tools.registrations.lock().unwrap();
        let winning = &held.database["second"]["shared-read"];
        let installed = fixture.tools.registry.get_tool("shared-read").unwrap();
        assert!(Arc::ptr_eq(&winning.handler, &installed.handler));
        let owners = fixture.owners.read().unwrap();
        assert_eq!(owners.mapping["read"], owners.mapping["shared-read"]);
        owners.mapping["read"].clone()
    };
    fixture.rows.set(vec![shared("first"), shared("second")]);
    mutator.reload().await.unwrap();
    fixture.settle().await;
    assert_ne!(verify(), "shared");
    fixture.rows.set(vec![shared("second"), shared("first")]);
    mutator.reload().await.unwrap();
    fixture.settle().await;
    assert_eq!(verify(), "shared");
    tasks.shutdown().await;
}

#[tokio::test]
async fn config_rechecks_new_db_prefix() {
    use super::cleanup::{config_snapshot, take_config};

    let mut fixture = test_fixture();
    fixture.prefixes.short_prefix_enabled = true;
    let (writer, reader) = colliding_ids();
    let natural = compute_short_server_prefix(&writer, 0).unwrap();
    let rehashed = compute_short_server_prefix(&reader, 1).unwrap();
    let snapshot = config_snapshot(&fixture.registry).await;
    let record = |id: &str| {
        let mut entry = server(&format!(
            r#"{{"server_id":"{id}","name":"{id}","transport":"http","url":"https://{id}.test"}}"#
        ));
        entry.fields.short_prefix = Some(natural.clone());
        entry
    };
    fixture.put_db_server(record(&writer)).await;
    snapshot
        .write()
        .await
        .config_servers
        .insert(reader.clone(), record(&reader));
    let specs = StagedTools::from([(reader.clone(), operation_handler(&natural, "read"))]);
    let staged = take_config(&snapshot, &specs).await;
    let builder = fixture.builder();
    let mut live = fixture.registry.write().await;
    let mutator = fixture.mutator(&builder);
    mutator.install_config(&mut live, staged, specs).unwrap();
    assert_eq!(
        live.config_servers[&reader].fields.short_prefix.as_ref(),
        Some(&rehashed)
    );
    drop(live);
    let full = format!("{rehashed}-read");
    let tool = fixture.tools.registry.get_tool(&full).unwrap();
    assert_eq!(tool.name, full);
    assert!(!fixture.tools.tools().contains(&format!("{natural}-read")));
    let owners = fixture.owners.read().unwrap();
    assert_eq!(owners.mapping["read"], rehashed);
    assert_eq!(owners.mapping[&full], rehashed);
}
