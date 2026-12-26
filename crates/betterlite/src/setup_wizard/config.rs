use std::io::{self, Write as _};
use std::path::Path;

use crate::provider_selection::{Provider, ProviderId};
use crate::yaml_escape::yaml_escape;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::NamedTempFile;

pub type Environment = IndexMap<String, SecretString>;

#[must_use]
pub fn build_config(providers: &[&Provider], env: &Environment, master: &SecretString) -> String {
    let mut remaining = env.clone();
    let mut lines = vec!["model_list:".to_owned()];
    for provider in providers {
        if provider
            .env_key
            .is_some_and(|key| !remaining.contains_key(key))
        {
            continue;
        }
        for model in models(provider, &mut remaining) {
            append_model(&mut lines, provider, &model, &mut remaining);
        }
    }
    lines.extend([
        String::new(),
        "general_settings:".to_owned(),
        format!("  master_key: \"{}\"", yaml_escape(master.expose_secret())),
        String::new(),
    ]);
    let real: Vec<_> = remaining
        .iter()
        .filter(|(name, _)| !name.starts_with("_LITELLM_"))
        .collect();
    if !real.is_empty() {
        lines.push("environment_variables:".to_owned());
        lines.extend(
            real.iter().map(|(name, value)| {
                format!("  {name}: \"{}\"", yaml_escape(value.expose_secret()))
            }),
        );
        lines.push(String::new());
    }
    lines.join("\n")
}
fn parameters(lines: &mut Vec<String>, provider: &Provider, env: &mut Environment) {
    if let Some(key) = provider.env_key.filter(|key| env.contains_key(*key)) {
        lines.push(format!("      api_key: os.environ/{key}"));
    }
    let base = provider.api_base.map(SecretString::from).or_else(|| {
        if provider.needs_api_base {
            env.shift_remove(&format!(
                "_LITELLM_AZURE_AI_API_BASE_{}",
                provider.id.as_str().to_uppercase()
            ))
        } else {
            None
        }
    });
    if let Some(endpoint) = base {
        lines.push(format!(
            "      api_base: \"{}\"",
            yaml_escape(endpoint.expose_secret())
        ));
    }
    if let Some(version) = provider.api_version {
        lines.push(format!("      api_version: {version}"));
    }
}
pub(super) fn save(path: &Path, text: &str) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| io::Error::other("config has no parent directory"))?;
    // The temporary file is owner-only and replaces the destination only after a complete write.
    let mut file = NamedTempFile::new_in(directory)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn models(provider: &Provider, remaining: &mut Environment) -> Vec<String> {
    if provider.id == ProviderId::Azure {
        let deployment = remaining.shift_remove("_LITELLM_AZURE_DEPLOYMENT_AZURE");
        deployment
            .filter(|value| !value.expose_secret().is_empty())
            .map(|name| format!("azure/{}", name.expose_secret()))
            .into_iter()
            .collect()
    } else {
        provider
            .models
            .iter()
            .map(|model| (*model).to_owned())
            .collect()
    }
}

fn append_model(
    lines: &mut Vec<String>,
    provider: &Provider,
    model: &str,
    remaining: &mut Environment,
) {
    let tail = model.rsplit('/').next().unwrap_or(model);
    let display = if provider.id == ProviderId::Azure {
        format!("azure-{tail}")
    } else {
        tail.to_owned()
    };
    lines.extend([
        format!("  - model_name: {display}"),
        "    litellm_params:".to_owned(),
        format!("      model: {model}"),
    ]);
    parameters(lines, provider, remaining);
}
