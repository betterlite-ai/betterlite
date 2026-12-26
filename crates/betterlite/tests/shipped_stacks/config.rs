use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::chatgpt_token_store::home::HomeEnvironment;
use regex::{Captures, Regex};
use serde::Deserialize;
use serde::de::IgnoredAny;

use super::compose::Compose;
use super::inputs::Stack;
use super::repository::Repository;

#[derive(Debug, Clone, Copy)]
pub(super) enum ConfigInput {
    Stack(Stack),
    Published,
}

#[derive(Deserialize)]
struct Deployments {
    model_list: Vec<IgnoredAny>,
}

impl ConfigInput {
    pub(super) fn prepare(
        self,
        repo: &Repository,
    ) -> (PathBuf, ConfigLoader<HomeEnvironment>, usize) {
        let (path, values) = self.resolve(repo);
        let source =
            fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let expected: Deployments = serde_saphyr::from_str(&source)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let config_loader = ConfigLoader {
            lookup: HomeEnvironment {
                variables: environment(&source, values),
                home: None,
            },
        };
        (path, config_loader, expected.model_list.len())
    }

    pub(super) fn resolve(self, repo: &Repository) -> (PathBuf, BTreeMap<String, String>) {
        match self {
            Self::Stack(stack) => {
                let (service, cli) = Compose::read(repo, stack).proxy_command();
                let config = cli.config.expect("stack needs --config");
                let path = repo.packaging.join(service.config_mount(&config));
                (path, service.environment)
            }
            Self::Published => {
                let variables = ["LITELLM_MASTER_KEY", "FAKE_OPENAI_API_BASE"]
                    .into_iter()
                    .map(|name| (name.to_owned(), placeholder(name).to_owned()))
                    .collect();
                (
                    repo.packaging.join("build_from_pip/litellm_config.yaml"),
                    variables,
                )
            }
        }
    }
}

fn environment(source: &str, values: BTreeMap<String, String>) -> BTreeMap<String, String> {
    let interpolation = Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)[^}]*\}").unwrap();
    let mut variables = values
        .into_iter()
        .fold(BTreeMap::new(), |mut entries, (name, value)| {
            let resolved = interpolation.replace_all(&value, |capture: &Captures<'_>| {
                let host = capture.get(1).unwrap().as_str();
                entries
                    .entry(host.to_owned())
                    .or_insert_with(|| placeholder(host).to_owned());
                placeholder(host)
            });
            entries.insert(name, resolved.into_owned());
            entries
        });
    let references = Regex::new(r"os\.environ/([A-Za-z_][A-Za-z0-9_]*)").unwrap();
    references.captures_iter(source).for_each(|capture| {
        let name = capture.get(1).unwrap().as_str();
        variables
            .entry(name.to_owned())
            .or_insert_with(|| placeholder(name).to_owned());
    });
    variables
}

fn placeholder(name: &str) -> &'static str {
    match name {
        "REDIS_PORT" => "6379",
        "REDIS_HOST" => "127.0.0.1",
        base if base.ends_with("_API_BASE") || base.ends_with("_BASE_URL") => "http://127.0.0.1:9",
        _ => "sk-placeholder",
    }
}
