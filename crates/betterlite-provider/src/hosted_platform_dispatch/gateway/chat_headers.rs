use std::io::Error as IoError;

use betterlite_openai::cloudflare_chat;
use betterlite_openai::fireworks_ai_chat::auth::{FireworksChatEnv, validate_environment};
use betterlite_openai::fireworks_ai_common::SessionParams;
use betterlite_openai::openai_base_config::Headers;
use http::{HeaderMap, HeaderName};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Error as JsonError;

use crate::hosted_platform_dispatch::call::CompletionCall;
use crate::hosted_platform_dispatch::context::first_secret;
use crate::operation::OperationError;
use crate::prepared::body::{authorization_value, header_value};

use super::{HostedPlatform, HostedSettings};

mod tests;

// validate_environment for the headers, a Bearer key for Together, Groq, Perplexity and NVIDIA.
pub(super) fn headers(
    platform: HostedPlatform,
    call: &CompletionCall,
    settings: &HostedSettings,
) -> Result<HeaderMap, OperationError> {
    let key = match platform {
        // _complete_fireworks_ai and _complete_together_ai pass no key of their own, so litellm.api_key is next
        HostedPlatform::FireworksAi | HostedPlatform::TogetherAi => {
            first_secret([call.api_key.as_ref(), settings.keys.api_key.as_ref()])
        }
        HostedPlatform::Groq
        | HostedPlatform::Cloudflare
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => call.api_key.clone(),
    }
    .ok_or(OperationError::MissingApiKey)?;
    let wire = wire_headers(platform, call, &key)?;
    let mut headers = HeaderMap::new();
    for (name, value) in &wire {
        let header =
            HeaderName::try_from(name.as_str()).map_err(|source| OperationError::Encode {
                source: JsonError::io(IoError::other(format!(
                    "the header name {name} is invalid: {source}"
                ))),
            })?;
        let encoded = if name.eq_ignore_ascii_case("authorization") {
            authorization_value(value)?
        } else {
            header_value(value, name)?
        };
        headers.insert(header, encoded);
    }
    Ok(headers)
}

fn wire_headers(
    platform: HostedPlatform,
    call: &CompletionCall,
    key: &SecretString,
) -> Result<Headers, OperationError> {
    let wire = match platform {
        HostedPlatform::FireworksAi => {
            let session = SessionParams::default();
            let env = FireworksChatEnv::default();
            validate_environment(
                Some(key),
                &call.headers.clone().unwrap_or_default(),
                &session,
                &env,
            )
            .map_err(|_error| OperationError::MissingApiKey)?
        }
        HostedPlatform::Cloudflare => cloudflare_chat::validate_environment(
            call.headers.clone().unwrap_or_default(),
            Some(key),
        )
        .map_err(|_error| OperationError::MissingApiKey)?,
        HostedPlatform::TogetherAi
        | HostedPlatform::Groq
        | HostedPlatform::Perplexity
        | HostedPlatform::NvidiaNim => {
            let mut wire = call.headers.clone().unwrap_or_default();
            wire.insert(
                String::from("Authorization"),
                format!("Bearer {}", key.expose_secret()),
            );
            if !wire.contains_key("Content-Type") && !wire.contains_key("content-type") {
                wire.insert(
                    String::from("Content-Type"),
                    String::from("application/json"),
                );
            }
            wire
        }
    };
    Ok(wire)
}
