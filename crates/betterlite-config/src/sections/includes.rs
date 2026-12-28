use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::env;
use std::fs::File;
use std::io::{self, ErrorKind, Read as _};
use std::path::{Component, Path, PathBuf};

use crate::loader::{ConfigError, ConfigLoader, EnvironmentLookup};
use crate::sections::Section;
use crate::sections::settings::settings_rules::JsonValue as Value;
use crate::types::Config;
use thiserror::Error;

pub const MAX_CONFIG_BYTES: u64 = 10 * 1024 * 1024;

pub type ConfigMap = BTreeMap<String, Value>;

pub struct Document {
    pub values: ConfigMap,
    pub remaining: u64,
}

impl From<ConfigMap> for Document {
    fn from(values: ConfigMap) -> Self {
        Self {
            values,
            remaining: MAX_CONFIG_BYTES,
        }
    }
}

#[derive(Debug, Default, serde::Deserialize)]
pub struct Raw {
    #[serde(default)]
    _marker: Option<()>,
}

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub converted: bool,
}

impl Section for Raw {
    type Settings = Settings;

    fn convert<L>(self, _lookup: &L) -> Result<Settings, ConfigError>
    where
        L: EnvironmentLookup,
    {
        Ok(Settings { converted: true })
    }
}

#[derive(Debug, Error)]
pub enum IncludeError {
    #[error("could not read config include {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid YAML in config include {path}: {source}")]
    Yaml {
        path: PathBuf,
        #[source]
        source: Box<serde_saphyr::Error>,
    },
    #[error("config include {path} must contain a mapping")]
    Root { path: PathBuf },
    #[error("'include' must be a list of file paths")]
    EntriesNotList,
    #[error("'include' entry at index {index} must be a string path")]
    EntryNotString { index: usize },
}

#[derive(Debug, Error)]
pub enum LoadError {
    #[error("could not resolve config includes: {source}")]
    Includes {
        #[source]
        source: IncludeError,
    },
    #[error("could not serialize resolved config: {source}")]
    Serialize {
        #[source]
        source: serde_json::Error,
    },
    #[error("could not load resolved config: {source}")]
    Config {
        #[source]
        source: ConfigError,
    },
}

pub fn resolve_includes<C>(config: C, path: &Path) -> Result<ConfigMap, IncludeError>
where
    Document: From<C>,
{
    let mut document = Document::from(config);
    let root = absolute_path(path)?;
    let mut loaded = BTreeSet::from([root.clone()]);
    let mut pending = VecDeque::new();
    queue_includes(&document.values, &root, &mut pending)?;
    let mut merged = without_include(document.values);

    while let Some((entry, declared_in)) = pending.pop_front() {
        let location = resolve_include_file_path(&entry, &declared_in, &root);
        if !loaded.insert(location.clone()) {
            continue;
        }
        let included = read_mapping(&location, &mut document.remaining)?;
        queue_includes(&included, &location, &mut pending)?;
        merged = merge(merged, without_include(included));
    }
    Ok(merged)
}

fn absolute_path(path: &Path) -> Result<PathBuf, IncludeError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        env::current_dir()
            .map(|directory| directory.join(path))
            .map_err(|source| IncludeError::Read {
                path: path.to_path_buf(),
                source,
            })?
    };
    Ok(normalize_path(&absolute))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

fn resolve_include_file_path(entry: &str, declared_in: &Path, root: &Path) -> PathBuf {
    let declared_relative = normalize_path(
        &declared_in
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(entry),
    );
    let root_relative = normalize_path(&root.parent().unwrap_or_else(|| Path::new("")).join(entry));
    if root_relative == declared_relative {
        return declared_relative;
    }
    if !root_relative.exists() {
        return declared_relative;
    }
    if !declared_relative.exists() {
        tracing::warn!(
            include = entry,
            declared_in = ?declared_in,
            fallback = ?root_relative,
            "config include was not found next to its declaring file; using the root-relative file"
        );
        return root_relative;
    }
    tracing::warn!(
        include = entry,
        declared_in = ?declared_in,
        declared = ?declared_relative,
        skipped = ?root_relative,
        "config include matched files next to both configs; using the declaring-relative file"
    );
    declared_relative
}

pub fn read_config_bytes(path: &Path, remaining: &mut u64) -> io::Result<Vec<u8>> {
    let limit = MAX_CONFIG_BYTES.min(*remaining);
    let mut reader = File::open(path)?.take(limit.saturating_add(1));
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes)?;
    *remaining = reader
        .limit()
        .checked_sub(1)
        .ok_or(ErrorKind::FileTooLarge)?;
    Ok(bytes)
}

pub fn read_source(path: &Path, remaining: &mut u64) -> io::Result<String> {
    String::from_utf8(read_config_bytes(path, remaining)?)
        .map_err(|error| io::Error::new(ErrorKind::InvalidData, error.utf8_error()))
}

pub fn parse_document(text: &str) -> Result<Value, Box<serde_saphyr::Error>> {
    // YAML diagnostics can otherwise expose secrets from neighboring lines.
    serde_saphyr::from_str_with_options(text, serde_saphyr::options! { with_snippet: false })
        .map_err(Box::new)
}

pub fn read_config(path: &Path) -> Result<Document, IncludeError> {
    let mut remaining = MAX_CONFIG_BYTES;
    let values = read_mapping(path, &mut remaining)?;
    Ok(Document { values, remaining })
}

fn read_mapping(path: &Path, remaining: &mut u64) -> Result<ConfigMap, IncludeError> {
    let source = read_source(path, remaining).map_err(|source| IncludeError::Read {
        path: path.to_path_buf(),
        source,
    })?;
    let value = parse_document(&source).map_err(|yaml_error| IncludeError::Yaml {
        path: path.to_path_buf(),
        source: yaml_error,
    })?;
    value_to_map(value, path)
}

fn value_to_map(value: Value, path: &Path) -> Result<ConfigMap, IncludeError> {
    match value {
        Value::Object(map) => Ok(map.into_iter().collect()),
        Value::Null => Ok(BTreeMap::new()),
        Value::Array(_) | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            Err(IncludeError::Root {
                path: path.to_path_buf(),
            })
        }
    }
}

pub fn include_entries(config: &ConfigMap) -> Result<Vec<&str>, IncludeError> {
    let Some(value) = config.get("include") else {
        return Ok(Vec::new());
    };
    let Some(entries) = value.as_array() else {
        return Err(IncludeError::EntriesNotList);
    };
    let mut paths = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let Some(entry_path) = entry.as_str() else {
            return Err(IncludeError::EntryNotString { index });
        };
        paths.push(entry_path);
    }
    Ok(paths)
}

fn queue_includes(
    config: &ConfigMap,
    declared_in: &Path,
    pending: &mut VecDeque<(String, PathBuf)>,
) -> Result<(), IncludeError> {
    for entry_path in include_entries(config)? {
        pending.push_back((entry_path.to_owned(), declared_in.to_path_buf()));
    }
    Ok(())
}

#[must_use]
pub fn without_include(mut config: ConfigMap) -> ConfigMap {
    config.remove("include");
    config
}

#[must_use]
pub fn merge(mut base: ConfigMap, included: ConfigMap) -> ConfigMap {
    for (key, included_value) in included {
        if let Some(base_value) = base.get_mut(&key)
            && let (Value::Array(base_values), Value::Array(included_values)) =
                (base_value, &included_value)
        {
            base_values.extend(included_values.iter().cloned());
            continue;
        }
        base.insert(key, included_value);
    }
    base
}

pub fn load_file<L, P>(loader: &ConfigLoader<L>, config_path: P) -> Result<Config, LoadError>
where
    L: EnvironmentLookup + Sync,
    P: AsRef<Path>,
{
    let path = config_path.as_ref();
    let config = read_config(path).map_err(|source| LoadError::Includes { source })?;
    let resolved =
        resolve_includes(config, path).map_err(|source| LoadError::Includes { source })?;
    let resolved_source =
        serde_json::to_string(&resolved).map_err(|source| LoadError::Serialize { source })?;
    loader
        .load(&resolved_source)
        .map_err(|config_error| LoadError::Config {
            source: config_error,
        })
}

mod tests;
