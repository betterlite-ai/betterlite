use betterlite_config::sections::mock_response::MockResponse;
use betterlite_config::sections::mock_response::selection::MockPermission;
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_openai::chat::MockSettings;
use secrecy::ExposeSecret;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};

use super::ChatDeployment;

// LiteLLM's generate_model_id hashes the model group and each litellm_params key and value, mock_response and mock_timeout included
pub(super) fn mock_model_id(
    entry: &ModelDeployment,
    mock: Option<&MockResponse>,
    mock_timeout: bool,
) -> Option<String> {
    if entry.model_info.id.is_some() {
        return None;
    }
    let params = &entry.litellm_params;
    let api_key = params.api_key.as_ref().map(ExposeSecret::expose_secret);
    let fields: [(&str, Option<String>); 10] = [
        ("model", params.model.clone()),
        ("api_base", params.api_base.clone()),
        ("api_key", api_key.map(str::to_owned)),
        ("api_version", params.api_version.clone()),
        ("timeout", params.timeout.map(|value| value.to_string())),
        (
            "stream_timeout",
            params.stream_timeout.map(|value| value.to_string()),
        ),
        (
            "max_retries",
            params.max_retries.map(|value| value.to_string()),
        ),
        ("rpm", params.rpm.map(|value| value.to_string())),
        ("tpm", params.tpm.map(|value| value.to_string())),
        ("weight", params.weight.map(|value| value.to_string())),
    ];
    let mut hasher = Sha256::new();
    hasher.update(entry.model_name.as_bytes());
    for (name, value) in fields {
        if let Some(text) = value {
            hasher.update(name.as_bytes());
            hasher.update(text.as_bytes());
        }
    }
    if let Some(response) = mock {
        hasher.update(b"mock_response");
        hasher.update(mock_id_value(response).as_bytes());
    }
    if mock_timeout {
        hasher.update(b"mock_timeout");
        hasher.update(b"True");
    }
    Some(hex::encode(hasher.finalize()))
}

// a string is hashed as given and a number vector as Python prints it; an object keeps betterlite's JSON text (deviation)
fn mock_id_value(mock: &MockResponse) -> String {
    match mock {
        MockResponse::Text(text) => text.clone(),
        MockResponse::Numbers(values) => {
            let parts: Vec<String> = values.iter().map(ToString::to_string).collect();
            format!("[{}]", parts.join(", "))
        }
        MockResponse::Object(_) => serde_json::to_string(mock).unwrap_or_default(),
    }
}

// LiteLLM's model id hashes litellm_params, mock_response and mock_timeout included, so deployments that differ only in one of them stay distinct
pub(super) fn mock_settings(config: &Config, deployments: &mut [ChatDeployment]) -> MockSettings {
    let section = &config.sections.mock_response;
    let mut responses = BTreeMap::new();
    let mut mock_timeouts = BTreeSet::new();
    for (index, deployment) in deployments.iter_mut().enumerate() {
        let selected = section.deployments.get(index).and_then(Option::as_ref);
        let flagged = section.mock_timeouts.get(index).copied().unwrap_or(false);
        if selected.is_some() || flagged {
            let entry = config.model_list.get(index);
            if let Some(id) = entry.and_then(|listed| mock_model_id(listed, selected, flagged)) {
                deployment.model_id = id;
            }
        }
        if let Some(response) = selected {
            responses.insert(deployment.model_id.clone(), response.clone());
        }
        if flagged {
            // the chat route only enters the executor for a model id with a mock response, so it carries a placeholder
            if !responses.contains_key(&deployment.model_id) {
                responses.insert(
                    deployment.model_id.clone(),
                    MockResponse::Text(String::new()),
                );
            }
            mock_timeouts.insert(deployment.model_id.clone());
        }
    }
    MockSettings {
        responses,
        mock_timeouts,
        usage: section.usage,
        // auth metadata is not wired yet, so a client mock field is always stripped until B052 and B057
        permission: MockPermission::default(),
    }
}
