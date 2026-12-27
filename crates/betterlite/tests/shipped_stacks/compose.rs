use std::collections::BTreeMap;
use std::iter::once;
use std::mem;
use std::path::Path;

use betterlite::proxy_cli::args::Cli;
use clap::Parser as _;
use serde::Deserialize;
use serde::de::IgnoredAny;

use super::dockerfile::Dockerfile;
use super::inputs::Stack;
use super::repository::{Repository, normalize};

#[derive(Debug, Deserialize)]
pub(super) struct Compose {
    pub(super) services: BTreeMap<String, Service>,
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct Service {
    pub(super) build: Option<Build>,
    pub(super) image: Option<String>,
    pub(super) command: Option<Vec<String>>,
    #[serde(default)]
    pub(super) environment: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) volumes: Vec<String>,
    pub(super) healthcheck: Option<Healthcheck>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Build {
    pub(super) context: Option<String>,
    pub(super) dockerfile: Option<String>,
    pub(super) target: Option<String>,
    #[serde(default)]
    pub(super) args: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) additional_contexts: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct Healthcheck {
    pub(super) test: Probe,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(super) enum Probe {
    List(Vec<String>),
    Text(String),
}

#[derive(Deserialize)]
pub(super) struct TracingProject {
    pub(super) name: String,
    pub(super) services: BTreeMap<String, LocalService>,
    pub(super) volumes: BTreeMap<String, Option<IgnoredAny>>,
}

#[derive(Deserialize)]
pub(super) struct LocalService {
    pub(super) ports: Vec<String>,
    pub(super) healthcheck: Option<StorageProbe>,
    #[serde(default)]
    pub(super) entrypoint: Vec<String>,
    #[serde(default)]
    pub(super) depends_on: BTreeMap<String, Dependency>,
}

#[derive(Deserialize)]
pub(super) struct Dependency {
    pub(super) condition: String,
}

#[derive(Deserialize)]
pub(super) struct StorageProbe {
    pub(super) test: Vec<String>,
    pub(super) interval: String,
    pub(super) timeout: String,
    pub(super) retries: u16,
}

impl TracingProject {
    pub(super) fn read(repo: &Repository) -> Self {
        let [file] = Stack::Tracing.files() else {
            panic!("the tracing stack must be standalone");
        };
        repo.yaml(file)
    }
}

#[derive(Deserialize)]
pub(super) struct Prometheus {
    pub(super) scrape_configs: Vec<Scrape>,
}

#[derive(Deserialize)]
pub(super) struct Scrape {
    pub(super) static_configs: Vec<Targets>,
}

#[derive(Deserialize)]
pub(super) struct Targets {
    pub(super) targets: Vec<String>,
}

impl Compose {
    pub(super) fn read(repo: &Repository, stack: Stack) -> Self {
        let (first, overlays) = stack.files().split_first().unwrap();
        overlays
            .iter()
            .flat_map(|file| repo.yaml::<Self>(file).services)
            .fold(repo.yaml::<Self>(first), |mut base, (name, service)| {
                base.services.entry(name).or_default().merge(service);
                base
            })
    }

    pub(super) fn proxy_command(mut self) -> (Service, Cli) {
        let service = self
            .services
            .remove("litellm")
            .expect("stack needs litellm service");
        let command = service
            .command
            .as_deref()
            .expect("stack must provide command");
        let cli = parse_command(command);
        (service, cli)
    }
}

impl Service {
    pub(super) fn assert_liveliness(&self, repo: &Repository) {
        if self.build.is_none() {
            return;
        }
        let Some(healthcheck) = &self.healthcheck else {
            return;
        };
        let test = healthcheck.test.text();
        assert!(
            test.split([' ', '\t', '\n', '\'', '"', '?', ';'])
                .any(|word| word.ends_with("/health/liveliness")),
            "healthcheck: {test}"
        );
        let port = self.port(repo).to_string();
        assert!(
            test.split(|character: char| !character.is_ascii_digit())
                .any(|number| number == port),
            "healthcheck does not name port {port}: {test}"
        );
        assert!(
            !test.to_lowercase().contains("python"),
            "native healthcheck invokes Python: {test}"
        );
    }

    fn merge(&mut self, overlay: Self) {
        if let Some(build) = overlay.build {
            if let Some(base) = &mut self.build {
                base.merge(build);
            } else {
                self.build = Some(build);
            }
        }
        self.image = overlay.image.or_else(|| self.image.take());
        self.command = overlay.command.or_else(|| self.command.take());
        self.healthcheck = overlay.healthcheck.or_else(|| self.healthcheck.take());
        self.environment.extend(overlay.environment);
        let volumes = mem::take(&mut self.volumes)
            .into_iter()
            .chain(overlay.volumes)
            .map(|volume| {
                let destination = volume
                    .split(':')
                    .nth(1)
                    .expect("volume needs container path")
                    .to_owned();
                (destination, volume)
            })
            .collect::<BTreeMap<_, _>>();
        self.volumes = volumes.into_values().collect();
    }

    pub(super) fn bind_mounts(&self) -> Vec<(&str, &str)> {
        self.volumes
            .iter()
            .filter_map(|volume| {
                let (source, rest) = volume.split_once(':').expect("volume needs container path");
                let destination = rest.split(':').next().unwrap();
                source.starts_with("./").then_some((source, destination))
            })
            .collect()
    }

    pub(super) fn config_mount(&self, path: &str) -> &str {
        self.bind_mounts()
            .into_iter()
            .find_map(|(source, destination)| (destination == path).then_some(source))
            .unwrap_or_else(|| panic!("--config {path} has no bind mount in this service"))
    }

    pub(super) fn port(&self, repo: &Repository) -> u16 {
        let command = self.command.clone().unwrap_or_else(|| {
            self.build
                .as_ref()
                .expect("service needs a command or a build")
                .dockerfile(repo)
                .array("CMD")
        });
        parse_command(&command)
            .port
            .expect("service must specify --port")
    }
}

impl Build {
    fn merge(&mut self, overlay: Self) {
        self.context = overlay.context.or_else(|| self.context.take());
        self.dockerfile = overlay.dockerfile.or_else(|| self.dockerfile.take());
        self.target = overlay.target.or_else(|| self.target.take());
        self.args.extend(overlay.args);
        self.additional_contexts.extend(overlay.additional_contexts);
    }

    fn dockerfile(&self, repo: &Repository) -> Dockerfile {
        let directory = self.context.as_deref().unwrap_or(".");
        let file = self.dockerfile.as_deref().unwrap_or("Dockerfile");
        assert!(
            Path::new(directory).is_relative(),
            "absolute context: {directory}"
        );
        assert!(Path::new(file).is_relative(), "absolute Dockerfile: {file}");
        let context = repo.packaging.join(directory);
        assert_eq!(
            context
                .canonicalize()
                .unwrap_or_else(|error| panic!("{}: {error}", context.display())),
            repo.root,
            "{file}: build.context"
        );
        Dockerfile::read(&context.join(file))
    }

    pub(super) fn assert_runtime(&self, repo: &Repository, name: &str) {
        let dockerfile = self.dockerfile(repo);
        assert_eq!(
            dockerfile.selected_stage(self.target.as_deref()),
            "runtime",
            "{name}"
        );
        if dockerfile.copies_from("dashboard") {
            let dashboard = self
                .additional_contexts
                .get("dashboard")
                .expect("missing dashboard context");
            assert!(
                Path::new(dashboard).is_relative(),
                "absolute dashboard: {dashboard}"
            );
            assert_eq!(
                normalize(&repo.packaging.join(dashboard)),
                repo.root.join("target/dashboard/dist")
            );
        }
    }
}

impl Probe {
    pub(super) fn text(&self) -> String {
        match self {
            Self::List(words) => words.join(" "),
            Self::Text(text) => text.clone(),
        }
    }
}

pub(super) fn parse_command(arguments: &[String]) -> Cli {
    Cli::try_parse_from(once("betterlite").chain(arguments.iter().map(String::as_str)))
        .unwrap_or_else(|error| panic!("command {arguments:?}: {error}"))
}

pub(super) fn image_repository(image: &str) -> &str {
    let without_digest = image.split('@').next().unwrap();
    match without_digest.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => repository,
        Some(_) | None => without_digest,
    }
}
