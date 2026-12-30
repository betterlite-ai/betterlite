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

use super::cleanup::{ConfigOrigin, server_names};
use super::ports::StagedTools;
use super::registration::secret_map;
use crate::server_record::ServerFields;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use rstest::rstest;

#[rstest]
#[case::name(|fields: &mut ServerFields| fields.name = "renamed".to_owned())]
#[case::server_name(|fields: &mut ServerFields| fields.server_name = Some("secondary".to_owned()))]
#[case::spec_path(|fields: &mut ServerFields| fields.spec_path = Some("replacement.json".to_owned()))]
#[case::url(|fields: &mut ServerFields| fields.url = Some("https://replacement.test".to_owned()))]
#[case::auth_type(|fields: &mut ServerFields| fields.auth_type = Some(MCPAuth::BearerToken))]
#[case::token(|fields: &mut ServerFields| fields.authentication_token = serde_json::from_str(r#""fixture-token""#).unwrap())]
#[case::token_header(|fields: &mut ServerFields| fields.upstream_token_header = Some("X-Key".to_owned()))]
#[case::static_headers(|fields: &mut ServerFields| {
    fields.static_headers = Some(BTreeMap::from([("X-Tenant".to_owned(), "other".to_owned())]));
})]
#[case::removed_headers(|fields: &mut ServerFields| fields.static_headers = None)]
fn admin_openapi_identity(#[case] change: fn(&mut ServerFields)) {
    let mut docs = server(
        r#"{"server_id":"id","name":"docs","transport":"http","url":"https://docs.test","spec_path":"openapi.json","static_headers":{"X-Tenant":"first"}}"#,
    );
    let origin = ConfigOrigin::from_fields(&docs.fields, Some(&docs.fields.name));
    assert!(origin == ConfigOrigin::from_fields(&docs.fields, Some(&docs.fields.name)));
    change(&mut docs.fields);
    assert!(origin != ConfigOrigin::from_fields(&docs.fields, Some(&docs.fields.name)));
}

#[test]
fn origin_headers_hide_values() {
    let raw = BTreeMap::from([("X-Tenant".to_owned(), "private-tenant".to_owned())]);
    let headers = secret_map(&raw);
    assert!(headers.contains_key("X-Tenant"));
    assert!(!format!("{headers:?}").contains("private-tenant"));
}

#[tokio::test]
async fn config_checks_upstream_headers() {
    let fixture = test_fixture();
    let mut docs = server(
        r#"{"server_id":"id","name":"docs","server_name":"docs","url":"https://docs.test","transport":"http","spec_path":"openapi.json","static_headers":{"X-Tenant":"first"}}"#,
    );
    let entries = serde_json::from_str(
        r#"{"docs":{"server_id":"id","url":"https://docs.test","spec_path":"openapi.json","static_headers":{"X-Tenant":"first"},"upstream_token_header":" "}}"#,
    )
    .unwrap();
    let source = ConfigOrigin::from_config(&entries, None).pop().unwrap();
    fixture.put_config_server(docs.clone()).await;
    let held = fixture.registry.read().await;
    assert!(source.installed(&held, "id").is_some());
    assert!(source.installed(&held, "missing").is_none());
    drop(held);
    docs.fields.static_headers = Some(BTreeMap::from([(
        "X-Tenant".to_owned(),
        "other".to_owned(),
    )]));
    fixture.put_config_server(docs.clone()).await;
    let replacement = fixture.registry.read().await;
    assert!(source.installed(&replacement, "id").is_none());
    drop(replacement);
    docs.fields.static_headers = None;
    fixture.put_config_server(docs).await;
    let removed = fixture.registry.read().await;
    assert!(source.installed(&removed, "id").is_none());
}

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

use crate::config_loader::config::McpServerConfig;
use crate::config_loader::error::ConfigError;
use crate::config_loader::loader::ConfigLoader;
use crate::config_loader::ports::ServerDefinitionCaches;
use crate::openapi_tools::tool::OpenApiTool;
use crate::openapi_tools::transport::{OpenApiTransport, ProxiedTransport};
use crate::server_build::BuildError;
use crate::tool_registry::openapi_handler::OpenApiToolHandler;
use indexmap::IndexMap;

type Rival = Option<(SharedRegistry, MCPServer)>;

// Mirrors the server's configuration load: stage each definition's handlers, then publish once.
struct ConfigStage {
    transport: Arc<ProxiedTransport>,
    staged: Mutex<StagedTools>,
    rival: Mutex<Rival>,
    watched: Option<SharedRegistry>,
    // The URL each invalidation saw, and whether a reader could get in at that moment.
    seen: Mutex<Vec<(Option<String>, bool)>>,
}

impl ConfigStage {
    fn new(rival: Rival) -> Self {
        Self {
            transport: Arc::new(ProxiedTransport(Arc::new(test_client()))),
            staged: Mutex::default(),
            rival: Mutex::new(rival),
            watched: None,
            seen: Mutex::default(),
        }
    }
}

impl OpenApiToolSink for ConfigStage {
    fn register_tool(
        &self,
        name: &str,
        description: &str,
        input_schema: Object,
        config: OpenApiToolConfig,
    ) {
        // An overlapping load installs its server while this load registers its first entry's tools.
        let rival = self.rival.lock().unwrap().take();
        if let Some((registry, server)) = rival {
            let mut held = registry.try_write().unwrap();
            held.config_servers
                .insert(server.fields.server_id.clone(), server);
        }
        let transport: Arc<dyn OpenApiTransport> = Arc::<ProxiedTransport>::clone(&self.transport);
        let handler = OpenApiToolHandler {
            tool: OpenApiTool::new(config),
            transport,
        };
        let tool = LocalTool {
            name: name.to_owned(),
            description: description.to_owned(),
            input_schema,
            handler: Arc::new(handler),
        };
        let mut staged = self.staged.lock().unwrap();
        let (_, tools) = staged.last_mut().unwrap();
        tools.insert(name.to_owned(), Arc::new(tool));
    }

    fn set_tool_owner(&self, _: &str, _: &str) {}

    fn rebuild_tool_name_mapping(&self) {}
}

impl ServerDefinitionCaches for ConfigStage {
    fn invalidate(&self, held: &ServerRegistry, server_id: &str) {
        let url = held.config_servers[server_id].fields.url.clone();
        let watched = self.watched.as_ref();
        let readable = watched.is_some_and(|registry| registry.try_read().is_ok());
        self.seen.lock().unwrap().push((url, readable));
        let mut staged = self.staged.lock().unwrap();
        staged.insert(server_id.to_owned(), ServerTools::new());
    }
}

async fn spec_upstream(tasks: &mut JoinSet<()>, reply: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = Router::new()
        .route(
            "/spec.json",
            get(|| async { r#"{"paths":{"/tool":{"get":{"operationId":"read"}}}}"# }),
        )
        .route("/tool", get(move || async move { reply }));
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

fn spec_entries(entries: &[(&str, &str, &str)]) -> String {
    let fields: Vec<String> = entries
        .iter()
        .map(|(name, server_id, upstream)| {
            format!(
                r#""{name}":{{"server_id":"{server_id}","transport":"http","url":"{upstream}","spec_path":"{upstream}/spec.json"}}"#
            )
        })
        .collect();
    format!("{{{}}}", fields.join(","))
}

async fn vacate_config_two(fixture: &Fixture) {
    let vacating =
        r#"{"server_id":"config-2","name":"vacating","transport":"http","short_prefix":"HwV"}"#;
    fixture.put_db_server(server(vacating)).await;
    let previous =
        r#"{"server_id":"config-129","name":"first","transport":"http","short_prefix":"o5V"}"#;
    fixture.put_config_server(server(previous)).await;
    let mut removed = row(PLAIN_ROW);
    removed.server_id = "config-2".to_owned();
    let builder = fixture.builder();
    fixture.mutator(&builder).remove(&removed).await;
    assert!(fixture.db_ids().await.is_empty());
}

async fn load_stage(
    fixture: &Fixture,
    stage: &ConfigStage,
    source: &str,
) -> Result<(), ConfigError> {
    let config: IndexMap<String, McpServerConfig> = serde_json::from_str(source).unwrap();
    let builder = fixture.builder();
    let loader = ConfigLoader {
        builder: &builder,
        slots: &fixture.discovery,
        registry: Arc::clone(&fixture.registry),
        dcr: &fixture.hydrator,
        tools: stage,
        instructions: &fixture.instructions,
        caches: stage,
        spec_fetcher: &fixture.spec_fetcher,
        client: &fixture.client,
        id_jag_gap: None,
    };
    loader.load(&config, None).await
}

async fn publish_stage(fixture: &Fixture, stage: ConfigStage, prefixes: &[(&str, &str)]) {
    let held = fixture.registry.read().await;
    for (id, prefix) in prefixes {
        let server = &held.config_servers[*id];
        assert_eq!(server.fields.short_prefix.as_deref(), Some(*prefix));
    }
    let specs = stage.staged.into_inner().unwrap();
    let change = ToolChange::Configure(specs, server_names(&held, &fixture.prefixes));
    fixture.tools.publish_tools(change, &fixture.owners);
}

async fn reply_of(fixture: &Fixture, name: &str) -> String {
    let tool = fixture.tools.registry.get_tool(name).unwrap();
    let context = OpenApiCallContext::default();
    let output = tool.handler.call(&Object::new(), &context).await.unwrap();
    let OpenApiToolOutput::Text(text) = output else {
        panic!("expected text from {name}")
    };
    text
}

fn assert_owners(fixture: &Fixture, owned: &[(&str, &str)], unowned: &str) {
    let owners = fixture.owners.read().unwrap();
    for (name, prefix) in owned {
        assert_eq!(owners.mapping[*name], *prefix);
    }
    assert!(!owners.mapping.contains_key(unowned));
}

#[tokio::test]
async fn config_reuses_vacated_prefix() {
    let mut tasks = JoinSet::new();
    let first = spec_upstream(&mut tasks, "first upstream").await;
    let second = spec_upstream(&mut tasks, "second upstream").await;
    let mut fixture = test_fixture();
    fixture.prefixes.short_prefix_enabled = true;
    assert_eq!(compute_short_server_prefix("config-129", 0).unwrap(), "HwV");
    assert_eq!(
        compute_short_server_prefix("config-129#1", 1).unwrap(),
        "kzJ"
    );
    vacate_config_two(&fixture).await;
    let stage = ConfigStage::new(None);
    let source = spec_entries(&[
        ("first", "config-129", first.as_str()),
        ("second", "config-129#1", second.as_str()),
    ]);
    load_stage(&fixture, &stage, &source).await.unwrap();
    let prefixes = [("config-129", "HwV"), ("config-129#1", "o5V")];
    publish_stage(&fixture, stage, &prefixes).await;
    assert_eq!(reply_of(&fixture, "HwV-read").await, "first upstream");
    assert_eq!(reply_of(&fixture, "o5V-read").await, "second upstream");
    assert!(fixture.tools.registry.get_tool("kzJ-read").is_none());
    let owned = [("HwV-read", "HwV"), ("o5V-read", "o5V"), ("read", "o5V")];
    assert_owners(&fixture, &owned, "kzJ-read");
    tasks.shutdown().await;
}

#[tokio::test]
async fn config_rechecks_prefix_at_install() {
    let mut tasks = JoinSet::new();
    let lead = spec_upstream(&mut tasks, "lead upstream").await;
    let fast = spec_upstream(&mut tasks, "fast upstream").await;
    let slow = spec_upstream(&mut tasks, "slow upstream").await;
    let mut fixture = test_fixture();
    fixture.prefixes.short_prefix_enabled = true;
    // config-2 takes HwV after this load started and before config-129 installs.
    let rival =
        server(r#"{"server_id":"config-2","name":"slow","transport":"http","short_prefix":"HwV"}"#);
    let stage = ConfigStage::new(Some((Arc::clone(&fixture.registry), rival)));
    let first = spec_entries(&[
        ("lead", "lead-id", lead.as_str()),
        ("fast", "config-129", fast.as_str()),
    ]);
    load_stage(&fixture, &stage, &first).await.unwrap();
    let second = spec_entries(&[("slow", "config-2", slow.as_str())]);
    load_stage(&fixture, &stage, &second).await.unwrap();
    let prefixes = [
        ("lead-id", "u2l"),
        ("config-129", "o5V"),
        ("config-2", "HwV"),
    ];
    publish_stage(&fixture, stage, &prefixes).await;
    assert_eq!(reply_of(&fixture, "o5V-read").await, "fast upstream");
    assert_eq!(reply_of(&fixture, "HwV-read").await, "slow upstream");
    let owned = [("o5V-read", "o5V"), ("HwV-read", "HwV")];
    assert_owners(&fixture, &owned, "kzJ-read");
    tasks.shutdown().await;
}

async fn second_takes_o5v(fixture: &Fixture, rival: Rival) {
    let mut tasks = JoinSet::new();
    let lead = spec_upstream(&mut tasks, "lead upstream").await;
    let second = spec_upstream(&mut tasks, "second upstream").await;
    let stage = ConfigStage::new(rival);
    let source = spec_entries(&[
        ("lead", "lead-id", lead.as_str()),
        ("second", "config-129#1", second.as_str()),
    ]);
    load_stage(fixture, &stage, &source).await.unwrap();
    publish_stage(fixture, stage, &[("config-129#1", "o5V")]).await;
    assert_eq!(reply_of(fixture, "o5V-read").await, "second upstream");
    assert!(fixture.tools.registry.get_tool("kzJ-read").is_none());
    assert_owners(fixture, &[("o5V-read", "o5V")], "kzJ-read");
    tasks.shutdown().await;
}

#[tokio::test]
async fn config_takes_freed_prefix() {
    let mut fixture = test_fixture();
    fixture.prefixes.short_prefix_enabled = true;
    let holder =
        r#"{"server_id":"config-129","name":"first","transport":"http","short_prefix":"o5V"}"#;
    fixture.put_config_server(server(holder)).await;
    // The competing replacement moves config-129 off o5V after this load started.
    let replacement =
        r#"{"server_id":"config-129","name":"first","transport":"http","short_prefix":"HwV"}"#;
    let rival = (Arc::clone(&fixture.registry), server(replacement));
    second_takes_o5v(&fixture, Some(rival)).await;
    let held = fixture.registry.read().await;
    let first = &held.config_servers["config-129"];
    assert_eq!(first.fields.short_prefix.as_deref(), Some("HwV"));
}

#[tokio::test]
async fn config_ignores_shadowed_prefix() {
    let mut fixture = test_fixture();
    fixture.prefixes.short_prefix_enabled = true;
    let hidden =
        r#"{"server_id":"config-129","name":"first","transport":"http","short_prefix":"o5V"}"#;
    fixture.put_config_server(server(hidden)).await;
    let row =
        r#"{"server_id":"config-129","name":"first","transport":"http","short_prefix":"HwV"}"#;
    fixture.put_db_server(server(row)).await;
    second_takes_o5v(&fixture, None).await;
}

fn db_row(server_id: &str, short_prefix: Option<String>) -> MCPServer {
    let mut row = server(r#"{"server_id":"row","name":"database","transport":"http"}"#);
    row.fields.server_id = server_id.to_owned();
    row.fields.short_prefix = short_prefix;
    row
}

#[tokio::test]
async fn exhausted_prefix_keeps_handler() {
    let mut tasks = JoinSet::new();
    let previous = spec_upstream(&mut tasks, "previous upstream").await;
    let next = spec_upstream(&mut tasks, "next upstream").await;
    let mut fixture = test_fixture();
    fixture.prefixes.short_prefix_enabled = true;
    let stage = ConfigStage::new(None);
    let first = spec_entries(&[("first", "config-129", previous.as_str())]);
    load_stage(&fixture, &stage, &first).await.unwrap();
    publish_stage(&fixture, stage, &[("config-129", "HwV")]).await;
    // Database rows hold every prefix config-129 can hash to.
    let blockers: Vec<MCPServer> = (0..1024_u32)
        .map(|attempt| {
            let prefix = compute_short_server_prefix("config-129", attempt).unwrap();
            db_row(&format!("blocker-{attempt}"), Some(prefix))
        })
        .collect();
    let rows = blockers
        .into_iter()
        .map(|row| (row.fields.server_id.clone(), row));
    fixture.registry.write().await.db_servers.extend(rows);
    let retry = ConfigStage::new(None);
    let second = spec_entries(&[("first", "config-129", next.as_str())]);
    let error = load_stage(&fixture, &retry, &second).await.unwrap_err();
    assert!(matches!(
        error,
        ConfigError::Build(BuildError::PrefixExhausted { attempts: 1024, .. })
    ));
    assert!(retry.staged.lock().unwrap().is_empty());
    assert_eq!(reply_of(&fixture, "HwV-read").await, "previous upstream");
    let held = fixture.registry.read().await;
    let kept = &held.config_servers["config-129"];
    assert_eq!(kept.fields.url.as_deref(), Some(previous.as_str()));
    drop(held);
    tasks.shutdown().await;
}

use crate::config_loader::id::generate_stable_server_id;
use betterlite_db::mcp_stored_contracts::MCPTransport;

const OAUTH_DOCS: &str = r#"{"docs":{"server_id":"docs-id","transport":"http","url":"https://mcp.test","auth_type":"oauth2","oauth2_flow":"authorization_code"}}"#;

// Deferred discovery runs on the slots' own tasks, and the fake fetcher answers at once.
async fn probed_urls(fixture: &Fixture) -> Vec<String> {
    sleep(Duration::from_millis(100)).await;
    fixture.fetcher.calls()
}

#[tokio::test]
async fn config_invalidates_before_readers() {
    let fixture = test_fixture();
    let old =
        r#"{"server_id":"docs-id","name":"docs","transport":"http","url":"https://old.test"}"#;
    fixture.put_config_server(server(old)).await;
    let mut stage = ConfigStage::new(None);
    stage.watched = Some(Arc::clone(&fixture.registry));
    let source = r#"{"docs":{"server_id":"docs-id","transport":"http","url":"https://new.test"}}"#;
    load_stage(&fixture, &stage, source).await.unwrap();
    let seen = stage.seen.into_inner().unwrap();
    assert_eq!(seen, [(Some("https://new.test".to_owned()), false)]);
}

// The caller primes discovery once the whole load is published.
#[tokio::test]
async fn config_load_stays_passive() {
    let fixture = test_fixture();
    let stage = ConfigStage::new(None);
    load_stage(&fixture, &stage, OAUTH_DOCS).await.unwrap();
    assert!(fixture.discovery.slot_exists("docs-id"));
    assert!(probed_urls(&fixture).await.is_empty());
}

fn generated_id(server_name: &str, url: &str) -> String {
    let auth = Some(MCPAuth::Oauth2);
    generate_stable_server_id(server_name, url, Some(MCPTransport::Http), auth, None)
}

#[tokio::test]
async fn database_row_keeps_slot() {
    let fixture = test_fixture();
    let plain = generated_id("docs", "https://docs.test");
    let pending = generated_id("wiki", "https://wiki.test");
    fixture.put_db_server(db_row(&plain, None)).await;
    fixture.put_db_server(db_row(&pending, None)).await;
    // Only the wiki row waits for discovery of its own.
    fixture.discovery.set_deferred(&pending, true);
    let source = r#"{
        "docs":{"transport":"http","url":"https://docs.test","auth_type":"oauth2","oauth2_flow":"authorization_code"},
        "wiki":{"transport":"http","url":"https://wiki.test","auth_type":"oauth2","oauth2_flow":"authorization_code"}
    }"#;
    let stage = ConfigStage::new(None);
    load_stage(&fixture, &stage, source).await.unwrap();
    let held = fixture.registry.read().await;
    assert!(held.config_servers.contains_key(&plain));
    assert!(held.config_servers.contains_key(&pending));
    drop(held);
    assert!(!fixture.discovery.slot_exists(&plain));
    assert!(fixture.discovery.slot_exists(&pending));
    assert!(probed_urls(&fixture).await.is_empty());
}
