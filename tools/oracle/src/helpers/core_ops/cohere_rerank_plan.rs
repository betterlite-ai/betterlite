use std::collections::BTreeMap;

use betterlite_config::sections::cohere_rerank_settings::Settings;
use betterlite_openai::api::responses_shapes::wire::WireDecodeLimits;
use betterlite_openai::cohere_rerank::{
    CohereRerankError, RerankParams, RerankVersion, complete_url, map_rerank_params,
    request_headers, transform_rerank_request, transform_rerank_response,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::json;

use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

mod tests;

const LIMITS: WireDecodeLimits = WireDecodeLimits {
    max_json_bytes: 0x0010_0000,
    max_event_bytes: 0x0004_0000,
    max_items: 10_000,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    calls: Vec<Call>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    version: RerankVersion,
    model: String,
    api_base: Option<String>,
    api_key: Option<String>,
    headers: BTreeMap<String, String>,
    settings: CaseSettings,
    options: RerankParams,
    non_default: RerankParams,
    responses: Vec<Reply>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    status: u16,
    body: String,
}

// the answers COHERE_API_KEY and CO_API_KEY give the leaf, beside the module's litellm.cohere_key
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaseSettings {
    #[serde(default)]
    cohere_api_key: Option<SecretString>,
    #[serde(default)]
    co_api_key: Option<SecretString>,
    #[serde(default)]
    cohere_key: Option<SecretString>,
}

impl CaseSettings {
    // get_secret_str("COHERE_API_KEY") or get_secret_str("CO_API_KEY") or litellm.cohere_key, an empty env answer reading the next
    fn headers(
        &self,
        caller: &BTreeMap<String, String>,
        api_key: Option<&SecretString>,
    ) -> Result<BTreeMap<String, String>, CohereRerankError> {
        let environment_key = [&self.cohere_api_key, &self.co_api_key]
            .into_iter()
            .flatten()
            .find(|secret| !secret.expose_secret().is_empty());
        let module = Settings {
            cohere_key: self.cohere_key.clone(),
        };
        request_headers(caller, api_key, environment_key, &module)
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut answers = Vec::with_capacity(input.calls.len());
        for call in &input.calls {
            let key = call.api_key.as_deref().map(SecretString::from);
            let mapped = map_rerank_params(call.version, &call.options, &call.non_default);
            let headers = call
                .settings
                .headers(&call.headers, key.as_ref())
                .or_value_error()?;
            let body =
                transform_rerank_request(call.version, &call.model, &mapped).or_value_error()?;
            for reply in &call.responses {
                match transform_rerank_response(reply.status, reply.body.as_bytes(), LIMITS) {
                    Err(CohereRerankError::ResponseJson { status, message }) => {
                        return Err(Box::new(HelperError {
                            class: "CohereError".to_owned(),
                            status: Some(status),
                            error_type: Some(None),
                            param: Some(None),
                            code: Some(None),
                            message,
                        }));
                    }
                    other => other.map(drop).or_value_error()?,
                }
            }
            answers.push(json!({
                "mapped": mapped,
                "url": complete_url(call.version, call.api_base.as_deref()),
                "headers": headers,
                "body": body,
            }));
        }
        Ok(json!(answers))
    }
}
