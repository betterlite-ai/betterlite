use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::conversion_error;
use super::types::{AsyncAnswer, RouterError, RouterStream};
use super::{RouterCompletion, SILENT_MODEL};
use crate::call_setup::RequestMap;
use crate::silent_experiment::{MirrorArgs, MirrorCall, MirrorInvocation, silent_targets};

// B8440's mirror call for a router deployment: acompletion on the target, then a stream drained to its end.
impl MirrorCall<Json> for RouterCompletion {
    type Error = RouterError;

    fn complete(
        &self,
        args: MirrorArgs<Json>,
    ) -> Pin<Box<dyn Future<Output = Result<(), Self::Error>> + Send + 'static>> {
        let router = self.clone();
        Box::pin(async move { mirror(router, args).await })
    }
}

// silent_kwargs carries the primary call's model and messages too; the target's own values replace them.
async fn mirror(router: RouterCompletion, args: MirrorArgs<Json>) -> Result<(), RouterError> {
    let encoded = serde_json::to_value(args.request).map_err(|error| conversion_error(&error))?;
    let mut request: RequestMap =
        serde_json::from_value(encoded).map_err(|error| conversion_error(&error))?;
    request.insert(String::from("model"), Json::Text(args.model));
    request.insert(String::from("messages"), Json::List(args.messages));
    request.insert(String::from("stream"), Json::Bool(args.stream));
    if let AsyncAnswer::Stream(mut stream) = router.acompletion(request).await? {
        while stream.next_chunk().await?.is_some() {}
    }
    Ok(())
}

// _silent_experiment_targets over the deployment params' silent_model, one invocation per target.
pub(crate) fn silent_mirrors(
    router: &RouterCompletion,
    params: &mut JsonObject,
    messages: &Json,
    request: &RequestMap,
) -> Result<Vec<MirrorInvocation<RouterCompletion, Json>>, RouterError> {
    let Some(silent) = params.shift_remove(SILENT_MODEL) else {
        return Ok(Vec::new());
    };
    let Json::List(items) = messages else {
        return Ok(Vec::new());
    };
    let encoded = serde_json::to_value(silent).map_err(|error| conversion_error(&error))?;
    let snapshot = serde_json::to_value(request)
        .map_err(|error| conversion_error(&error))?
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut invocations = Vec::new();
    for target in silent_targets(Some(&encoded)) {
        invocations.push(MirrorInvocation {
            call: Arc::new(router.clone()),
            target,
            messages: items.clone(),
            request: snapshot.clone(),
        });
    }
    Ok(invocations)
}
