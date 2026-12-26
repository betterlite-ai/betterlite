#![cfg(test)]

#[path = "shipped_stacks/compose.rs"]
mod compose;
#[path = "shipped_stacks/config.rs"]
mod config;
#[path = "shipped_stacks/dockerfile.rs"]
mod dockerfile;
#[path = "shipped_stacks/inputs.rs"]
mod inputs;
#[path = "shipped_stacks/repository.rs"]
mod repository;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::chatgpt_token_store::home::HomeEnvironment;
use betterlite_config::sections::includes::load_file;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use compose::{Compose, Prometheus, Service, TracingProject, image_repository, parse_command};
use config::ConfigInput;
use dockerfile::{Dockerfile, Instruction};
use inputs::{DATABASE_IMAGE, NON_ROOT_IMAGE, PUBLISHED_PACKAGE, SOURCE_IMAGE, Stack, Startup};
use repository::Repository;

#[rstest]
#[case::source_image(SOURCE_IMAGE)]
#[case::database_image(DATABASE_IMAGE)]
#[case::non_root_image(NON_ROOT_IMAGE)]
fn rust_image_matches_toolchain(#[case] image: &str) {
    let repo = Repository::open();
    let toolchain = repo.toml("rust-toolchain.toml");
    let channel = toolchain["toolchain"]["channel"].as_str().unwrap();
    let prefix = format!("{channel}-");
    let dockerfile = Dockerfile::read(&repo.root.join(image));
    let tags = dockerfile.rust_tags();
    assert!(!tags.is_empty(), "{image}: no Rust builder");
    assert!(
        tags.iter().all(|tag| tag.starts_with(prefix.as_str())),
        "{image}: all Rust tags must start with {prefix}, found {tags:?}"
    );
}

#[rstest]
#[case::source_image(SOURCE_IMAGE)]
#[case::database_image(DATABASE_IMAGE)]
#[case::non_root_image(NON_ROOT_IMAGE)]
fn builder_copies_workspace(#[case] image: &str) {
    let repo = Repository::open();
    let manifest = repo.toml("Cargo.toml");
    let members = manifest["workspace"]["members"].as_array().unwrap();
    let dockerfile = Dockerfile::read(&repo.root.join(image));
    let sources = dockerfile.local_sources("COPY");
    let required = [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        ".cargo/config.toml",
    ];
    required
        .into_iter()
        .chain(members.iter().map(|member| {
            member
                .as_str()
                .unwrap()
                .trim_start_matches("./")
                .split('/')
                .next()
                .unwrap()
        }))
        .for_each(|source| {
            assert!(
                sources.contains(&source),
                "{image}: builder does not copy {source}"
            );
        });
}

#[rstest]
#[case::source_image(SOURCE_IMAGE)]
#[case::database_image(DATABASE_IMAGE)]
#[case::non_root_image(NON_ROOT_IMAGE)]
#[case::published_package(PUBLISHED_PACKAGE)]
fn copy_sources_exist(#[case] image: &str) {
    let repo = Repository::open();
    let dockerfile = Dockerfile::read(&repo.root.join(image));
    let copies = dockerfile.local_sources("COPY");
    let additions = dockerfile.local_sources("ADD");
    copies
        .iter()
        .chain(additions.iter().filter(|source| !source.contains("://")))
        .for_each(|source| {
            let path = repo.root.join(source);
            assert!(
                Path::new(source).is_relative()
                    && path
                        .canonicalize()
                        .is_ok_and(|file| file.starts_with(&repo.root)),
                "{image}: missing source in build context: {source}"
            );
        });
}

#[test]
#[should_panic(expected = "JSON-array COPY")]
fn rejects_json_stage_copy() {
    let copy = Instruction {
        name: "COPY".to_owned(),
        arguments: r#"--from=builder ["/app/script", "/bin/"]"#.to_owned(),
    };
    copy.source_paths(Path::new("Dockerfile"));
}

#[rstest]
#[case::source_image(SOURCE_IMAGE)]
#[case::database_image(DATABASE_IMAGE)]
#[case::non_root_image(NON_ROOT_IMAGE)]
#[case::published_package(PUBLISHED_PACKAGE)]
fn entrypoint_script_is_copied(#[case] image: &str) {
    let repo = Repository::open();
    let dockerfile = Dockerfile::read(&repo.root.join(image));
    let entrypoint = dockerfile.array("ENTRYPOINT");
    let script = entrypoint.first().expect("ENTRYPOINT must not be empty");
    let name = script
        .strip_prefix("/app/docker/")
        .expect("ENTRYPOINT must use /app/docker/");
    let source = format!("packaging/docker/{name}");
    assert!(
        Path::new(name).is_relative() && repo.packaging.join(name).is_file(),
        "{image}: missing entrypoint {source}"
    );
    let sources = dockerfile.local_sources("COPY");
    assert!(
        sources.contains(&source.as_str()) || sources.contains(&"packaging/docker"),
        "{image}: ENTRYPOINT {script} is not copied from packaging/docker"
    );
}

#[rstest]
#[case::root_stack(Stack::Root)]
#[case::hardened_stack(Stack::Hardened)]
#[case::tracing_stack(Stack::Tracing)]
fn compose_build_wiring(#[case] stack: Stack) {
    let repo = Repository::open();
    let compose = Compose::read(&repo, stack);
    assert!(
        compose
            .services
            .get("litellm")
            .is_some_and(|service| service.build.is_some()),
        "{stack:?}: no proxy build"
    );
    compose
        .services
        .iter()
        .filter_map(|(name, service)| service.build.as_ref().map(|build| (name, build)))
        .for_each(|(name, build)| build.assert_runtime(&repo, name));
}

#[rstest]
#[case::root_stack(Stack::Root)]
#[case::hardened_stack(Stack::Hardened)]
#[case::quickstart_stack(Stack::Quickstart)]
#[case::tracing_stack(Stack::Tracing)]
fn bind_mounts_exist(#[case] stack: Stack) {
    let repo = Repository::open();
    Compose::read(&repo, stack)
        .services
        .values()
        .flat_map(Service::bind_mounts)
        .for_each(|(source, _destination)| {
            let path = repo.packaging.join(source);
            assert!(
                path.canonicalize()
                    .is_ok_and(|file| file.is_file() && file.starts_with(&repo.packaging)),
                "{stack:?}: invalid bind mount {source}"
            );
        });
}

#[rstest]
#[case::source_image(Startup::Image(SOURCE_IMAGE))]
#[case::database_image(Startup::Image(DATABASE_IMAGE))]
#[case::non_root_image(Startup::Image(NON_ROOT_IMAGE))]
#[case::hardened_stack(Startup::Stack(Stack::Hardened))]
#[case::tracing_stack(Startup::Stack(Stack::Tracing))]
fn command_parses_in_stack(#[case] startup: Startup) {
    let repo = Repository::open();
    match startup {
        Startup::Image(image) => {
            let dockerfile = Dockerfile::read(&repo.root.join(image));
            let cli = parse_command(&dockerfile.array("CMD"));
            assert_eq!(cli.config, None, "{image}: an image has no config mount");
        }
        Startup::Stack(stack) => {
            let (service, cli) = Compose::read(&repo, stack).proxy_command();
            if let Some(path) = cli.config {
                service.config_mount(&path);
            }
        }
    }
}

#[rstest]
#[case::hardened_stack(ConfigInput::Stack(Stack::Hardened))]
#[case::published_package(ConfigInput::Published)]
#[case::tracing_stack(ConfigInput::Stack(Stack::Tracing))]
fn config_loads_in_stack(#[case] input: ConfigInput) {
    let repo = Repository::open();
    let (path, config_loader, count) = input.prepare(&repo);
    let loaded = load_file(&config_loader, &path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(
        loaded.model_list.len(),
        count,
        "{}: lost deployments",
        path.display()
    );
}

#[rstest]
#[case::hardened_stack(Stack::Hardened)]
#[case::tracing_stack(Stack::Tracing)]
fn missing_key_stops_load(#[case] stack: Stack) {
    let repo = Repository::open();
    let (path, mut config_loader, _count) = ConfigInput::Stack(stack).prepare(&repo);
    config_loader.lookup.variables.remove("OPENAI_API_KEY");
    let error = load_file(&config_loader, &path).unwrap_err();
    assert!(
        error.to_string().contains("OPENAI_API_KEY"),
        "{}: {error}",
        path.display()
    );
}

#[rstest]
#[case::empty_default("", "unset")]
#[case::exported("sk-test", "sk-test")]
fn tracing_key_at_startup(#[case] key: &str, #[case] expected: &str) {
    let repo = Repository::open();
    let project = TracingProject::read(&repo);
    let (script, shell) = project.services["litellm"].entrypoint.split_last().unwrap();
    let image = Dockerfile::read(&repo.root.join(SOURCE_IMAGE));
    assert_eq!(image.array("ENTRYPOINT"), [script.as_str()]);
    let (proxy, _cli) = Compose::read(&repo, Stack::Tracing).proxy_command();
    assert_eq!(proxy.environment["OPENAI_API_KEY"], "${OPENAI_API_KEY:-}");
    // Substitute a probe for the image script to observe its environment and arguments without Docker.
    let output = Command::new("setpriv")
        .args(["--pdeathsig", "KILL", "--"])
        .args(shell.iter().map(|word| word.replace("$$", "$")))
        .args([
            "/bin/sh",
            "-c",
            r#"printf '%s\n' "${OPENAI_API_KEY-unset}" "$@""#,
            "--",
        ])
        .args(proxy.command.unwrap())
        .env_clear()
        .env("OPENAI_API_KEY", key)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{expected}\n--config\n/app/tracing-config.yaml\n--port\n4000\n")
    );
}

#[test]
fn tracing_uses_clickhouse() {
    let repo = Repository::open();
    // Use only the service environment so generated placeholders cannot hide a missing reference.
    let (path, mut variables) = ConfigInput::Stack(Stack::Tracing).resolve(&repo);
    let endpoint = "http://default:local-tracing@clickhouse:8123";
    assert_eq!(variables["CLICKHOUSE_URL"], endpoint);
    assert_eq!(variables["CLICKHOUSE_READER_URL"], endpoint);
    assert_eq!(variables["CLICKHOUSE_DATABASE"], "litellm");
    assert_eq!(variables["LITELLM_MASTER_KEY"], "local-tracing-master-key");
    let host_key = "sk-tracing-fixture";
    let interpolation = variables.insert("OPENAI_API_KEY".to_owned(), host_key.to_owned());
    assert_eq!(interpolation.as_deref(), Some("${OPENAI_API_KEY:-}"));
    let config_loader = ConfigLoader {
        lookup: HomeEnvironment {
            variables,
            home: None,
        },
    };
    let loaded = load_file(&config_loader, path).unwrap();
    let [deployment] = loaded.model_list.as_slice() else {
        panic!("expected one tracing deployment");
    };
    assert_eq!(deployment.model_name, "gpt-6.1-sol");
    let params = &deployment.litellm_params;
    assert_eq!(params.model.as_deref(), Some("openai/gpt-6.1-sol"));
    assert_eq!(params.api_key.as_ref().unwrap().expose_secret(), host_key);
    let master_key = loaded.general_settings.master_key.as_ref().unwrap();
    assert_eq!(master_key.expose_secret(), "local-tracing-master-key");
    let tracing = &loaded.sections.agent_tracing;
    assert!(tracing.enabled);
    let writer = tracing.clickhouse_url.as_ref().unwrap();
    let reader = tracing.clickhouse_reader_url.as_ref().unwrap();
    assert_eq!(writer.expose_secret(), endpoint);
    assert_eq!(reader.expose_secret(), endpoint);
    assert_eq!(tracing.clickhouse_database, "litellm");
}

#[test]
fn tracing_project_layout() {
    let repo = Repository::open();
    let project = TracingProject::read(&repo);
    assert_eq!(project.name, "litellm-tracing");
    assert_eq!(project.services.len(), 3);
    let proxy = &project.services["litellm"];
    assert_eq!(proxy.ports, ["127.0.0.1:4002:4000"]);
    assert_eq!(project.services["db"].ports, ["127.0.0.1:15432:5432"]);
    assert_eq!(
        project.services["clickhouse"].ports,
        ["127.0.0.1:18123:8123"]
    );
    assert_eq!(proxy.depends_on.len(), 2);
    assert_eq!(proxy.depends_on["db"].condition, "service_healthy");
    assert_eq!(proxy.depends_on["clickhouse"].condition, "service_healthy");
    assert_eq!(project.volumes.len(), 2);
    assert!(project.volumes["postgres_data"].is_none());
    assert!(project.volumes["clickhouse_data"].is_none());
}

#[rstest]
#[case::postgres("db", &["CMD-SHELL", "pg_isready -U litellm -d litellm"], 10)]
#[case::clickhouse(
    "clickhouse",
    &[
        "CMD", "clickhouse-client", "--user", "default",
        "--password", "local-tracing", "--query", "SELECT 1",
    ],
    20
)]
fn tracing_storage_probes(#[case] name: &str, #[case] command: &[&str], #[case] retries: u16) {
    let repo = Repository::open();
    let project = TracingProject::read(&repo);
    let check = project.services[name].healthcheck.as_ref().unwrap();
    assert_eq!(check.test.as_slice(), command);
    assert_eq!(check.interval, "5s");
    assert_eq!(check.timeout, "5s");
    assert_eq!(check.retries, retries);
}

#[test]
fn prometheus_scrapes_proxy() {
    let repo = Repository::open();
    let prometheus: Prometheus = repo.yaml("packaging/docker/prometheus.yml");
    let compose = Compose::read(&repo, Stack::Root);
    let targets = prometheus
        .scrape_configs
        .iter()
        .flat_map(|job| job.static_configs.iter().flat_map(|config| &config.targets))
        .collect::<Vec<_>>();
    assert!(!targets.is_empty(), "prometheus.yml: no scrape targets");
    assert!(
        targets.iter().all(|target| {
            let (name, port) = target
                .split_once(':')
                .expect("prometheus.yml: target must be service:port");
            let service = compose
                .services
                .get(name)
                .expect("prometheus.yml: missing target service");
            port.parse::<u16>().unwrap() == service.port(&repo)
        }),
        "prometheus.yml: target port differs from service port: {targets:?}"
    );
}

#[rstest]
#[case::root_stack(Stack::Root)]
#[case::hardened_stack(Stack::Hardened)]
#[case::tracing_stack(Stack::Tracing)]
fn healthcheck_probes_liveliness(#[case] stack: Stack) {
    let repo = Repository::open();
    Compose::read(&repo, stack)
        .services
        .values()
        .for_each(|service| service.assert_liveliness(&repo));
}

#[test]
fn image_repository_is_shared() {
    let repo = Repository::open();
    let repositories = Stack::ALL
        .into_iter()
        .flat_map(|stack| {
            Compose::read(&repo, stack)
                .services
                .into_values()
                .filter_map(|service| service.image)
        })
        .filter_map(|image| {
            assert!(!image.to_lowercase().contains("berriai"), "{image}");
            let repository = image_repository(&image);
            let last = repository.rsplit('/').next().unwrap();
            assert_ne!(last, "litellm", "{image}");
            (last == "betterlite").then_some(repository.to_owned())
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        repositories.len(),
        1,
        "betterlite images must share a repository: {repositories:?}"
    );
}
