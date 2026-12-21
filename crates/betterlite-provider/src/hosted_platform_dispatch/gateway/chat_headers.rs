use betterlite_openai::chat::ChatRequest;
use betterlite_openai::cloudflare_chat;
use betterlite_openai::fireworks_ai_chat::auth::{FireworksChatEnv, validate_environment};
use betterlite_openai::fireworks_ai_common::SessionParams;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::request::HeaderEntries;
use http::HeaderMap;
use secrecy::SecretString;

use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::hosted_platform_dispatch::context::first_secret;
use crate::operation::OperationError;
use crate::prepared::body::headers::{
    insert_sources, merge_header_entries, merged_sources, sdk_headers_from_entries, supplied_error,
    validated_wire_headers,
};

use super::HostedPlatform::{Cloudflare, FireworksAi, Groq, NvidiaNim, Perplexity, TogetherAi};
use super::{HostedPlatform, HostedSettings};

mod tests;

// validate_environment for the headers, a Bearer key for Together, Groq, Perplexity and NVIDIA.
pub(super) fn headers(
    platform: HostedPlatform,
    call: &CompletionCall,
    settings: &HostedSettings,
    request: &ChatRequest,
) -> Result<HeaderMap, OperationError> {
    let key = match platform {
        // _complete_fireworks_ai and _complete_together_ai pass no key of their own, so litellm.api_key is next
        FireworksAi | TogetherAi => {
            first_secret([call.api_key.as_ref(), settings.keys.api_key.as_ref()])
        }
        Groq | Cloudflare | Perplexity | NvidiaNim => call.api_key.clone(),
    }
    .ok_or(OperationError::MissingApiKey)?;
    let mut entries = request.supplied_header_entries().map_err(supplied_error)?;
    if let Some(resolved) = &call.headers {
        entries = merge_header_entries(&entries, resolved);
    }
    wire_headers(platform, &entries, &key, settings.experimental_handler)
}

fn wire_headers(
    platform: HostedPlatform,
    entries: &HeaderEntries,
    key: &SecretString,
    experimental: bool,
) -> Result<HeaderMap, OperationError> {
    let wire = match platform {
        FireworksAi => {
            let session = SessionParams::default();
            let env = FireworksChatEnv::default();
            let given = entries.clone().into_iter().collect();
            let validated = validate_environment(Some(key), &given, &session, &env)
                .map_err(|_error| OperationError::MissingApiKey)?;
            merge_header_entries(entries, &validated)
        }
        Cloudflare => {
            let given = entries.clone().into_iter().collect();
            let validated = cloudflare_chat::validate_environment(given, Some(key))
                .map_err(|_error| OperationError::MissingApiKey)?;
            merge_header_entries(entries, &validated)
        }
        Perplexity | NvidiaNim if !experimental => {
            return sdk_headers_from_entries(Some(key), entries);
        }
        TogetherAi | Groq | Perplexity | NvidiaNim => return validated_wire_headers(key, entries),
    };
    let mut headers = HeaderMap::new();
    insert_sources(&mut headers, merged_sources(Headers::new(), &wire))?;
    Ok(headers)
}

#[cfg(test)]
mod accept_tests {
    use betterlite_openai::request::HeaderEntries;
    use secrecy::SecretString;

    use super::{HostedPlatform, wire_headers};

    #[test]
    fn experimental_handler_sends_no_accept_of_its_own() {
        let headers = wire_headers(
            HostedPlatform::Perplexity,
            &HeaderEntries::new(),
            &SecretString::from("key"),
            true,
        )
        .expect("the experimental handler headers");
        assert!(headers.get("accept").is_none());
    }
}
