use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use betterlite_config::sections::includes::{
    ConfigMap, Document, MAX_CONFIG_BYTES, parse_document, read_source, resolve_includes,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_pyhost::json_values::JsonObject;
use betterlite_server_management::bucket_config::includes::load_config_from_bucket;
use betterlite_server_management::bucket_config::object::BucketObjectReader;
use betterlite_server_management::bucket_config::source::BucketConfigSource;

use super::environ::{Workers, off_runtime};
use super::error::OverlayError;

// The bucket reader matches LITELLM_CONFIG_BUCKET_TYPE and is built where the cloud clients are
pub struct ConfigSource {
    pub config_file_path: Option<PathBuf>,
    pub bucket_reader: Option<Arc<dyn BucketObjectReader>>,
}

// get_config's first step: the bucket when LITELLM_CONFIG_BUCKET_NAME is set, else the file, else an empty config
pub async fn read_config(
    source: &ConfigSource,
    env: &BTreeMap<String, String>,
    workers: &Workers,
) -> Result<ConfigMap, OverlayError> {
    if let Some(bucket) = BucketConfigSource::from_environment(env)? {
        let Some(reader) = &source.bucket_reader else {
            return Err(OverlayError::NoBucketReader);
        };
        return load_config_from_bucket(&bucket, reader.as_ref())
            .await?
            .ok_or(OverlayError::NothingLoaded);
    }
    let Some(path) = &source.config_file_path else {
        let empty_section = || JsonValue::Object(JsonObject::new());
        return Ok(ConfigMap::from([
            ("model_list".to_owned(), JsonValue::Array(Vec::new())),
            ("general_settings".to_owned(), empty_section()),
            ("router_settings".to_owned(), empty_section()),
            ("litellm_settings".to_owned(), empty_section()),
        ]));
    };
    let root = path.clone();
    off_runtime(workers, move || read_file(&root)).await?
}

fn read_file(root: &Path) -> Result<ConfigMap, OverlayError> {
    let mut remaining = MAX_CONFIG_BYTES;
    let text = read_source(root, &mut remaining).map_err(|source| {
        let path = root.to_path_buf();
        if source.kind() == ErrorKind::NotFound {
            OverlayError::ConfigFileMissing { path }
        } else {
            OverlayError::ReadConfigFile { path, source }
        }
    })?;
    let values = parse_config_file(root, &text)?;
    resolve_includes(Document { values, remaining }, root).map_err(OverlayError::Includes)
}

// The YAML step on its own: the fuzz target and the corpus replay parse exactly what a reload parses.
pub fn parse_config_file(path: &Path, text: &str) -> Result<ConfigMap, OverlayError> {
    let parsed = parse_document(text).map_err(|source| OverlayError::ConfigYaml {
        path: path.to_path_buf(),
        source,
    })?;
    match parsed {
        JsonValue::Object(fields) => Ok(fields.into_iter().collect()),
        JsonValue::Null => Err(OverlayError::ConfigEmpty),
        JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Array(_) => {
            Err(OverlayError::ConfigNotMapping {
                path: path.to_path_buf(),
            })
        }
    }
}
