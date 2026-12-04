use std::collections::BTreeMap;

use betterlite_prompts::builtin::Field;
use chrono::Utc;
use indexmap::IndexMap;

use crate::operation::OperationError;
use crate::petals::config::{PetalsConfig, max_new_tokens_default as petals_max_tokens};
use crate::petals::request::{RequestBody as PetalsRequestBody, RequestContext};
use crate::prepared::body;
use crate::self_hosted_dispatch::native::{ChatCall, raised};
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::triton::generate::{TritonGenerateConfig, max_tokens_default as triton_max_tokens};
use crate::triton::request::TransformInput;
use crate::triton::router::{TritonRequest, transform_request as triton_request};

use super::super::super::replies;

pub(super) async fn triton_body(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
    base: &str,
) -> Result<TritonRequest, OperationError> {
    let max_tokens = triton_max_tokens(&runtime.environment)
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let config = TritonGenerateConfig {
        prompts: &runtime.prompt_factory,
        now: Utc::now(),
        max_tokens_default: max_tokens,
    };
    let optional: IndexMap<String, Field> = body::convert(call.optional_params.clone())?;
    let messages = replies::builtin_messages(&call.messages)?;
    let input = TransformInput {
        model: &call.model,
        messages: &messages,
        optional_params: &optional,
    };
    triton_request(&config, base, &input)
        .await
        .map_err(|error| raised(error.status(), error.to_string()))
}

pub(super) async fn petals_body(
    call: &ChatCall,
    runtime: &SelfHostedRuntime,
) -> Result<PetalsRequestBody, OperationError> {
    let max_tokens = petals_max_tokens(&runtime.environment)
        .map_err(|error| raised(error.status(), error.to_string()))?;
    let config = PetalsConfig {
        max_length: None,
        max_new_tokens: max_tokens,
        do_sample: None,
        temperature: None,
        top_k: None,
        top_p: None,
        repetition_penalty: None,
    };
    let messages = replies::builtin_messages(&call.messages)?;
    let custom_prompts = BTreeMap::new();
    let context = RequestContext {
        config: &config,
        prompts: &runtime.prompt_factory,
        custom_prompts: &custom_prompts,
        now: Utc::now(),
    };
    context
        .transform_request(
            &call.model,
            &messages,
            call.api_base.as_deref(),
            &call.optional_params,
        )
        .await
        .map_err(|error| raised(error.status(), error.to_string()))
}
