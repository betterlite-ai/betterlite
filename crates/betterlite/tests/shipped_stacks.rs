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

use rstest::rstest;

use compose::{Compose, Prometheus, image_repository, parse_command};
use config::ConfigInput;
use dockerfile::Dockerfile;
use inputs::{DATABASE_IMAGE, NON_ROOT_IMAGE, PUBLISHED_PACKAGE, SOURCE_IMAGE, Stack, Startup};
use repository::{Repository, normalize};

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
    tags.iter().for_each(|tag| {
        assert!(
            tag.starts_with(&prefix),
            "{image}: {tag} must start with {prefix}"
        );
    });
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
            assert!(
                repo.root.join(source).exists(),
                "{image}: missing source {source}"
            );
        });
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
    let sources = dockerfile.local_sources("COPY");
    assert!(
        sources.contains(&source.as_str()) || sources.contains(&"packaging/docker"),
        "{image}: ENTRYPOINT {script} is not copied from packaging/docker"
    );
}

#[rstest]
#[case::root_stack(Stack::Root)]
#[case::hardened_stack(Stack::Hardened)]
fn compose_build_wiring(#[case] stack: Stack) {
    let repo = Repository::open();
    let compose = Compose::read(&repo, stack);
    let builds = compose
        .services
        .iter()
        .filter_map(|(name, service)| service.build.as_ref().map(|build| (name, build)))
        .collect::<Vec<_>>();
    assert!(!builds.is_empty(), "{stack:?}: no build services");
    builds.iter().for_each(|(name, build)| {
        let context = repo.packaging.join(build.context.as_deref().unwrap_or("."));
        assert_eq!(
            context
                .canonicalize()
                .unwrap_or_else(|error| panic!("{stack:?}/{name}: {}: {error}", context.display())),
            repo.root,
            "{stack:?}/{name}: build.context"
        );
        let dockerfile = build.dockerfile(&repo);
        assert_eq!(
            dockerfile.selected_stage(build.target.as_deref()),
            "runtime",
            "{stack:?}/{name}"
        );
        if dockerfile.copies_from("dashboard") {
            let dashboard = build
                .additional_contexts
                .get("dashboard")
                .expect("missing dashboard context");
            assert_eq!(
                normalize(&repo.packaging.join(dashboard)),
                repo.root.join("target/dashboard/dist")
            );
        }
    });
}

#[rstest]
#[case::root_stack(Stack::Root)]
#[case::hardened_stack(Stack::Hardened)]
#[case::quickstart_stack(Stack::Quickstart)]
fn bind_mounts_exist(#[case] stack: Stack) {
    let repo = Repository::open();
    let compose = Compose::read(&repo, stack);
    compose.services.iter().for_each(|(name, service)| {
        service
            .bind_mounts()
            .iter()
            .for_each(|(source, _destination)| {
                assert!(
                    repo.packaging.join(source).is_file(),
                    "{stack:?}/{name}: missing mount {source}"
                );
            });
    });
}

#[rstest]
#[case::source_image(Startup::Image(SOURCE_IMAGE))]
#[case::database_image(Startup::Image(DATABASE_IMAGE))]
#[case::non_root_image(Startup::Image(NON_ROOT_IMAGE))]
#[case::hardened_stack(Startup::Stack(Stack::Hardened))]
fn command_parses_in_stack(#[case] startup: Startup) {
    let repo = Repository::open();
    match startup {
        Startup::Image(image) => {
            let dockerfile = Dockerfile::read(&repo.root.join(image));
            let cli = parse_command(&dockerfile.array("CMD"));
            assert_eq!(cli.config, None, "{image}: an image has no config mount");
        }
        Startup::Stack(stack) => {
            let compose = Compose::read(&repo, stack);
            let service = compose.services.get("litellm").unwrap();
            let command = service
                .command
                .as_ref()
                .expect("stack must provide command");
            let cli = parse_command(command);
            if let Some(path) = cli.config {
                service.config_mount(&path);
            }
        }
    }
}

#[rstest]
#[case::hardened_stack(ConfigInput::Stack(Stack::Hardened))]
#[case::published_package(ConfigInput::Published)]
fn config_loads_in_stack(#[case] input: ConfigInput) {
    let repo = Repository::open();
    let (path, variables) = input.resolve(&repo);
    config::assert_loads(&path, variables);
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
    targets.iter().for_each(|target| {
        let (name, port) = target
            .split_once(':')
            .expect("prometheus.yml: target must be service:port");
        let service = compose
            .services
            .get(name)
            .expect("prometheus.yml: missing target service");
        assert_eq!(
            port.parse::<u16>().unwrap(),
            service.port(&repo),
            "prometheus.yml: {target}"
        );
    });
}

#[rstest]
#[case::root_stack(Stack::Root)]
#[case::hardened_stack(Stack::Hardened)]
fn healthcheck_probes_liveliness(#[case] stack: Stack) {
    let repo = Repository::open();
    let compose = Compose::read(&repo, stack);
    compose
        .services
        .iter()
        .filter(|(_name, service)| service.build.is_some())
        .for_each(|(name, service)| {
            if let Some(healthcheck) = &service.healthcheck {
                let test = healthcheck.test.text();
                assert!(
                    test.contains("/health/liveliness"),
                    "{stack:?}/{name}: {test}"
                );
                let port = service.port(&repo).to_string();
                assert!(
                    test.split(|character: char| !character.is_ascii_digit())
                        .any(|number| number == port),
                    "{stack:?}/{name}: {test}"
                );
                assert!(
                    !test.to_lowercase().contains("python"),
                    "{stack:?}/{name}: {test}"
                );
            }
        });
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
            if last == "betterlite" {
                Some(repository.to_owned())
            } else {
                None
            }
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        repositories.len(),
        1,
        "betterlite images must share a repository: {repositories:?}"
    );
}
