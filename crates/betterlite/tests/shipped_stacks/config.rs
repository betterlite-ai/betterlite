use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::chatgpt_token_store::home::HomeEnvironment;
use betterlite_config::sections::includes::load_file;
use regex::Regex;
use serde::Deserialize;
use serde::de::IgnoredAny;

use super::compose::{Compose, parse_command};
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
    pub(super) fn resolve(self, repo: &Repository) -> (PathBuf, BTreeMap<String, String>) {
        match self {
            Self::Stack(stack) => {
                let mut compose = Compose::read(repo, stack);
                let service = compose
                    .services
                    .remove("litellm")
                    .expect("stack needs litellm service");
                let cli = parse_command(
                    service
                        .command
                        .as_ref()
                        .expect("stack needs --config command"),
                );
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

pub(super) fn environment(
    source: &str,
    values: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let interpolation = Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)[^}]*\}").unwrap();
    let mut variables = BTreeMap::new();
    values.into_iter().for_each(|(name, value)| {
        interpolation.captures_iter(&value).for_each(|capture| {
            let host = capture.get(1).unwrap().as_str();
            variables
                .entry(host.to_owned())
                .or_insert_with(|| placeholder(host).to_owned());
        });
        let resolved = interpolation.replace_all(&value, |capture: &regex::Captures<'_>| {
            placeholder(capture.get(1).unwrap().as_str()).to_owned()
        });
        variables.insert(name, resolved.into_owned());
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

pub(super) fn placeholder(name: &str) -> &'static str {
    match name {
        "REDIS_PORT" => "6379",
        "REDIS_HOST" => "127.0.0.1",
        base if base.ends_with("_API_BASE") || base.ends_with("_BASE_URL") => "http://127.0.0.1:9",
        _ => "sk-placeholder",
    }
}

pub(super) fn assert_loads(path: &Path, variables: BTreeMap<String, String>) {
    let source =
        fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let expected: Deployments = serde_saphyr::from_str(&source)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    let loader = ConfigLoader {
        lookup: HomeEnvironment {
            variables: environment(&source, variables),
            home: None,
        },
    };
    let loaded =
        load_file(&loader, path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    assert_eq!(
        loaded.model_list.len(),
        expected.model_list.len(),
        "{}: lost deployments",
        path.display()
    );
}
