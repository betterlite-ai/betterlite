use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::AttemptContext;
use super::types::{AsyncAnswer, RouterError};
use super::{RouterCompletion, SILENT_MODEL};
use crate::call_setup::RequestMap;
use crate::silent_experiment::{MirrorArgs, MirrorCall, MirrorInvocation, silent_targets};

// silent_kwargs keeps the caller's key but pops litellm_logging_obj, so a mirror never logs into the primary request
pub(crate) struct RouterMirror {
    router: RouterCompletion,
    caller: Option<Arc<UserAPIKeyAuth>>,
}

// B8440's mirror call for a router deployment: acompletion on the target, then a stream drained to its end.
impl MirrorCall<Json> for RouterMirror {
    type Error = RouterError;

    fn complete(
        &self,
        args: MirrorArgs<Json>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Self::Error>> + Send + 'static>> {
        let router = self.router.clone();
        let caller = self.caller.clone();
        Box::pin(async move { mirror(router, caller, args).await })
    }
}

// silent_kwargs carries the primary call's model and messages too; the target's own values replace them.
async fn mirror(
    router: RouterCompletion,
    caller: Option<Arc<UserAPIKeyAuth>>,
    args: MirrorArgs<Json>,
) -> Result<(), RouterError> {
    let encoded = serde_json::to_value(args.request)?;
    let mut request: RequestMap = serde_json::from_value(encoded)?;
    request.insert(String::from("model"), Json::Text(args.model));
    request.insert(String::from("messages"), Json::List(args.messages));
    request.insert(String::from("stream"), Json::Bool(args.stream));
    let answer = router.acompletion(request, None, caller.as_deref()).await?;
    if let AsyncAnswer::Stream(mut stream) = answer {
        while stream.next_chunk().await?.is_some() {}
    }
    Ok(())
}

// _silent_experiment_targets over the deployment params' silent_model, one invocation per target.
pub(crate) fn silent_mirrors(
    router: &RouterCompletion,
    params: &mut JsonObject,
    context: &AttemptContext,
) -> Result<Vec<MirrorInvocation<RouterMirror, Json>>, RouterError> {
    let Some(silent) = params.shift_remove(SILENT_MODEL) else {
        return Ok(Vec::new());
    };
    let Json::List(items) = &context.messages else {
        return Ok(Vec::new());
    };
    let encoded = serde_json::to_value(silent)?;
    let snapshot = serde_json::to_value(&context.request)?
        .as_object()
        .cloned()
        .unwrap_or_default();
    let call = Arc::new(RouterMirror {
        router: router.clone(),
        caller: context.scope.caller.clone(),
    });
    let mut invocations = Vec::new();
    for target in silent_targets(Some(&encoded)) {
        invocations.push(MirrorInvocation {
            call: Arc::clone(&call),
            target,
            messages: items.clone(),
            request: snapshot.clone(),
        });
    }
    Ok(invocations)
}
