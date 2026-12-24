use std::sync::Arc;

use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_guardrails::aim::settings::{AimGuardrail, AimParams};
use betterlite_guardrails::aim::stream::{
    AimSocketConnector, AimStreamChunk, inspect_output_stream,
};
use betterlite_guardrails::aim::transport::{AimPoster, AimWebSocketConnector, HttpPoster};
use betterlite_guardrails::lasso_masking::wire::ModelResponseShape;
use betterlite_guardrails::third_party_hooks_a::aim::{
    AimRequestHook, hook as aim_hook, post_call_success,
};
use betterlite_guardrails::third_party_hooks_a::error::ThirdPartyHookError;
use betterlite_guardrails::third_party_init_a::aim::AimArgs;
use betterlite_models::utf8_text::decode_replacing_invalid;
use futures_util::stream::{StreamExt as _, iter as stream_iter};
use indexmap::IndexMap;

use super::{
    ClassBuildError, ClassPorts, DEFAULT_TIMEOUT, DuringCall, GuardrailBase, GuardrailFailure,
    GuardrailValue, HookFuture, LiveGuardrail, MOD, Object, POST, PRE, PostCall, PreCall,
    PreCallOutcome, PromptVendorError, STREAM, SharedEnvironment, StreamItem, UserAPIKeyAuth,
    VendorHook, VendorStream, convert, forward_raw, hook_identity, hook_moderation,
    hook_post_success, hook_pre_call, hook_streaming_iterator, key_text, optional_duration,
    response_object, should_run,
};

struct AimVendorHook {
    guard: AimGuardrail,
    base: GuardrailBase,
}

impl VendorHook for AimVendorHook {
    hook_identity!("AimGuardrail", PRE | MOD | POST | STREAM);
    hook_pre_call!(this, key, data, call_type, {
        if should_run(&this.base, &*data, PreCall)? {
            let alias = SessionRecord::from_auth(key).key_alias;
            aim_hook(
                &this.guard,
                &mut *data,
                AimRequestHook::PreCall,
                call_type,
                alias.as_deref(),
            )
            .await
            .map_err(aim_failure)?;
        }
        Ok(())
    });
    hook_moderation!(this, key, data, call_type, {
        if should_run(&this.base, &*data, DuringCall)? {
            let alias = key.and_then(|value| SessionRecord::from_auth(value).key_alias);
            aim_hook(
                &this.guard,
                &mut *data,
                AimRequestHook::Moderation,
                call_type,
                alias.as_deref(),
            )
            .await
            .map_err(aim_failure)?;
        }
        Ok(())
    });
    hook_post_success!(this, key, data, response, {
        if !should_run(&this.base, &*data, PostCall)?
            || response_object(response) != Some("chat.completion")
        {
            return Ok(Some(response.clone()));
        }
        let alias = key.and_then(|value| SessionRecord::from_auth(value).key_alias);
        let mut shape: ModelResponseShape = convert(response)?;
        post_call_success(&this.guard, &*data, &mut shape, alias.as_deref())
            .await
            .map_err(aim_failure)?;
        *response = convert(&shape)?;
        Ok(Some(response.clone()))
    });
    hook_streaming_iterator!(this, stream, {
        let VendorStream {
            key,
            data,
            mut input,
            output,
        } = stream;
        if !should_run(&this.base, &*data, PostCall)? {
            forward_raw(input, output).await;
            return Ok(None);
        }
        let mut chunks = Vec::new();
        while let Some(item) = input.recv().await {
            let text = match item {
                StreamItem::Json(value) => serde_json::to_string(&value)
                    .map_err(|error| GuardrailFailure::Other(error.to_string()))?,
                StreamItem::Bytes(bytes) => decode_replacing_invalid(&bytes),
            };
            chunks.push(AimStreamChunk(text));
        }
        let alias = key_text(key, "key_alias");
        let inspected =
            inspect_output_stream(&this.guard, stream_iter(chunks), &*data, alias.as_deref())
                .await
                .map_err(|error| aim_failure(ThirdPartyHookError::from(error)))?;
        let mut verified = Box::pin(inspected);
        while let Some(item) = verified.next().await {
            let chunk = item.map_err(|error| aim_failure(ThirdPartyHookError::from(error)))?;
            let value: GuardrailValue = convert(&chunk)?;
            if output.send(StreamItem::Json(value)).await.is_err() {
                break;
            }
        }
        Ok(None)
    });
}

fn aim_failure(error: ThirdPartyHookError) -> GuardrailFailure {
    match error {
        ThirdPartyHookError::Rejection { status, detail, .. } => {
            let code = status.as_u16();
            match detail {
                GuardrailValue::Object(fields) => GuardrailFailure::HttpObject {
                    status: code,
                    detail: fields.into_iter().collect::<IndexMap<_, _>>(),
                },
                GuardrailValue::Text(text) => GuardrailFailure::Http {
                    status: code,
                    detail: text,
                },
                other @ (GuardrailValue::Null
                | GuardrailValue::Boolean(_)
                | GuardrailValue::SignedInteger(_)
                | GuardrailValue::UnsignedInteger(_)
                | GuardrailValue::Decimal(_)
                | GuardrailValue::Array(_)) => GuardrailFailure::Http {
                    status: code,
                    detail: serde_json::to_string(&other).unwrap_or_default(),
                },
            }
        }
        failure @ (ThirdPartyHookError::Failure { .. }
        | ThirdPartyHookError::ConductMissingPackage(_)
        | ThirdPartyHookError::Aim(_)
        | ThirdPartyHookError::Akto(_)
        | ThirdPartyHookError::Lakera(_)
        | ThirdPartyHookError::Lasso(_)) => GuardrailFailure::Http {
            status: failure.status_code().as_u16(),
            detail: failure.to_string(),
        },
    }
}

pub(crate) fn build(
    ports: &ClassPorts,
    args: &AimArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let timeout = optional_duration(args.timeout, "timeout")?.unwrap_or(DEFAULT_TIMEOUT);
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let poster: Arc<dyn AimPoster> = Arc::new(HttpPoster {
        client: ports.client.client.clone(),
    });
    let connector: Arc<dyn AimSocketConnector> = Arc::new(AimWebSocketConnector);
    let params = AimParams {
        guardrail_name: Some(args.name.clone()),
        api_key: args.api_key.clone(),
        api_base: args.api_base.clone(),
        inspect_embeddings: args.inspect_embeddings,
        litellm_version: None,
    };
    let guard = AimGuardrail::new(params, &environment, poster, connector, Some(timeout))
        .map_err(PromptVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(AimVendorHook {
        guard,
        base: base.clone(),
    })))
}
