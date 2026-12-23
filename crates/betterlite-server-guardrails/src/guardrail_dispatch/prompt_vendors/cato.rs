use std::sync::Arc;

use betterlite_auth::key_context::view::token_view;
use betterlite_auth::session_token_codec::record::SessionRecord;
use betterlite_guardrails::cato::error::{CatoError, ModelStreamError};
use betterlite_guardrails::cato::inspection::CallerArgs;
use betterlite_guardrails::cato::inspection::hooks::{
    moderation_hook, pre_call_hook, streaming_iterator_hook,
};
use betterlite_guardrails::cato::inspection::output::{ResponseKind, post_call_success_hook};
use betterlite_guardrails::cato::{CatoGuardrail, CatoParams};
use betterlite_guardrails::hook_registry::kinds::CatoNetworksArgs;
use tokio::sync::mpsc;

use super::{
    ClassBuildError, ClassPorts, DuringCall, GuardrailBase, GuardrailFailure, GuardrailValue,
    HookFuture, LiveGuardrail, MOD, Object, POST, PRE, PostCall, PreCall, PreCallOutcome,
    PromptVendorError, STREAM, STREAM_CAPACITY, SharedEnvironment, StreamItem, UserAPIKeyAuth,
    VendorHook, VendorStream, forward_raw, hook_identity, hook_moderation, hook_post_success,
    hook_pre_call, hook_streaming_iterator, key_text, response_object, should_run, stream_value,
};

struct CatoVendorHook {
    guard: CatoGuardrail,
    base: GuardrailBase,
}

fn caller_identity(key: Option<&UserAPIKeyAuth>) -> (Option<String>, Option<String>) {
    key.map_or((None, None), |credential| {
        (
            SessionRecord::from_auth(credential).key_alias,
            token_view(credential).user_email,
        )
    })
}

impl VendorHook for CatoVendorHook {
    hook_identity!("CatoNetworksGuardrail", PRE | MOD | POST | STREAM);
    hook_pre_call!(this, key, data, call_type, {
        if should_run(&this.base, &*data, PreCall)? {
            let (alias, email) = caller_identity(Some(key));
            let caller = CallerArgs {
                key_alias: alias.as_deref(),
                user_email: email.as_deref(),
            };
            pre_call_hook(&this.guard, &mut *data, call_type, caller)
                .await
                .map_err(|error| cato_failure(&error))?;
        }
        Ok(())
    });
    hook_moderation!(this, key, data, call_type, {
        if should_run(&this.base, &*data, DuringCall)? {
            let (alias, email) = caller_identity(key);
            let caller = CallerArgs {
                key_alias: alias.as_deref(),
                user_email: email.as_deref(),
            };
            moderation_hook(&this.guard, &mut *data, call_type, caller)
                .await
                .map_err(|error| cato_failure(&error))?;
        }
        Ok(())
    });
    hook_post_success!(this, key, data, response, {
        if !should_run(&this.base, &*data, PostCall)? {
            return Ok(Some(response.clone()));
        }
        let kind = match response_object(response) {
            Some("chat.completion") => ResponseKind::Chat,
            Some("response") => ResponseKind::Responses,
            None | Some(_) => return Ok(Some(response.clone())),
        };
        let (alias, email) = caller_identity(key);
        let caller = CallerArgs {
            key_alias: alias.as_deref(),
            user_email: email.as_deref(),
        };
        post_call_success_hook(&this.guard, &*data, caller, kind, &mut *response)
            .await
            .map_err(|error| cato_failure(&error))?;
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
        let alias = key_text(key, "key_alias");
        let email = key_text(key, "user_email");
        let caller = CallerArgs {
            key_alias: alias.as_deref(),
            user_email: email.as_deref(),
        };
        let (chunk_tx, chunk_rx) =
            mpsc::channel::<Result<GuardrailValue, ModelStreamError>>(STREAM_CAPACITY);
        let (scanned_tx, mut scanned_rx) = mpsc::channel::<GuardrailValue>(STREAM_CAPACITY);
        let forward = async move {
            while let Some(item) = input.recv().await {
                if chunk_tx.send(Ok(stream_value(item))).await.is_err() {
                    break;
                }
            }
        };
        let scan = streaming_iterator_hook(&this.guard, &*data, caller, chunk_rx, scanned_tx);
        let relay = async move {
            while let Some(value) = scanned_rx.recv().await {
                if output.send(StreamItem::Json(value)).await.is_err() {
                    break;
                }
            }
        };
        let ((), outcome, ()) = tokio::join!(forward, scan, relay);
        outcome.map_err(|error| cato_failure(&error))?;
        Ok(None)
    });
}

fn cato_failure(error: &CatoError) -> GuardrailFailure {
    GuardrailFailure::Http {
        status: error.status_code().as_u16(),
        detail: error.to_string(),
    }
}

pub(crate) fn build(
    ports: &ClassPorts,
    args: &CatoNetworksArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let environment = SharedEnvironment(Arc::clone(&ports.environment));
    let params = CatoParams {
        guardrail_name: Some(args.base.guardrail_name.clone()),
        api_key: args.base.api_key.clone(),
        api_base: args.base.api_base.clone(),
        inspect_embeddings: args.inspect_embeddings,
        ssl_verify: args.ssl_verify.clone(),
        timeout: args.base.timeout,
    };
    let guard = CatoGuardrail::new(params, &environment).map_err(PromptVendorError::from)?;
    Ok(LiveGuardrail::Vendor(Box::new(CatoVendorHook {
        guard,
        base: base.clone(),
    })))
}
