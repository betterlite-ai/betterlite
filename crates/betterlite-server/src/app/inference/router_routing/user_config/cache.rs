use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::AttemptScope;

use super::Routed;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::response_cache::attempt::CacheAttempt;
use crate::app::inference::response_cache::replay::AnswerShape;
use crate::app::inference::response_cache::step::FormedCall;
use crate::app::inference::response_cache::{Found, cache_step, stored_chat};
use crate::app::inference::router_routing::failure::class_failure;
use crate::app::inference::user_router::UserRouter;
use crate::messages_call::outcome::MessagesOutcome;
use crate::state::ServerState;

// the client decorator around the litellm.acompletion the user router calls; cache_responses is off unless the proxy already holds a cache
pub(super) async fn cache_attempt(
    state: &ServerState,
    user: &UserRouter,
    request: &RequestMap,
    scope: &AttemptScope,
) -> Option<Box<CacheAttempt>> {
    let args = cache_kwargs(user, request)?;
    let step = cache_step(&state.shared.chat_calls.1, state).await?;
    step.begin_formed(FormedCall {
        call_type: CachingSupportedCallType::Acompletion,
        args: &args,
        logging: scope
            .logging
            .as_ref()
            .map(|handle| Arc::clone(&handle.state)),
    })
}

// Router._acompletion's kwargs on the group's first user row, as the proxy route keys its own rows: the row's model, the messages, caching, the data, then metadata.model_group
fn cache_kwargs(user: &UserRouter, request: &RequestMap) -> Option<RequestMap> {
    let router = user.router.get()?;
    // a streamed answer is not replayed through this port, so a stream goes upstream uncached (docs/deviations/B10433.yaml)
    if !router.cache_responses.load(Ordering::SeqCst)
        || matches!(request.get("stream"), Some(Json::Bool(true)))
    {
        return None;
    }
    let group = text_of(request, "model")?;
    let catalog = router.catalog_snapshot();
    let row = catalog
        .models
        .get(*catalog.name_index.get(&group)?.first()?)?;
    let mut kwargs = RequestMap::new();
    for name in ["model", "api_base"] {
        if let Some(value) = row.litellm_params.get(name) {
            kwargs.insert(name.to_owned(), value.clone());
        }
    }
    let messages = request.get("messages").cloned().unwrap_or(Json::Null);
    kwargs.insert("messages".to_owned(), messages);
    kwargs.insert("caching".to_owned(), Json::Bool(true));
    let fields = request.iter().filter(|(name, _)| name.as_str() != "model");
    kwargs.extend(fields.map(|(name, value)| (name.clone(), value.clone())));
    let tagged = (String::from("model_group"), Json::Text(group));
    match kwargs.get_mut("metadata") {
        Some(Json::Object(metadata)) => {
            metadata.insert(tagged.0, tagged.1);
        }
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => {
            kwargs.insert(
                "metadata".to_owned(),
                Json::Object(RequestMap::from([tagged])),
            );
        }
    }
    Some(kwargs)
}

// a stored chat answer goes out as the call's message, with the key get_custom_headers stamps as x-litellm-cache-key
pub(super) async fn hit(lookup: Option<&mut CacheAttempt>) -> Option<Routed> {
    let Found::Hit { answer, cache_key } = lookup?.found().await else {
        return None;
    };
    let AnswerShape::Body(body) = answer.shape else {
        return None;
    };
    let mut hidden = answer.hidden;
    hidden.extend(cache_key.map(|key| (String::from("cache_key"), Json::Text(key))));
    Some(match (converted(body), converted(hidden)) {
        (Ok(replayed), Ok(stamped)) => Ok(MessagesOutcome::Message {
            body: replayed,
            hidden: stamped,
        }),
        (Err(class), _) | (_, Err(class)) => Err(class_failure(&class)),
    })
}

// wrapper_async stores the call's result before the route's post-call hook rewrites it
pub(super) fn store(attempt: Option<&CacheAttempt>, outcome: &MessagesOutcome) {
    let (Some(stored), MessagesOutcome::Message { body, .. }) = (attempt, outcome) else {
        return;
    };
    match serde_json::from_value::<JsonObject>(JsonValue::Object(body.clone())) {
        Ok(kept) => stored.store(&stored_chat(kept)),
        Err(error) => tracing::warn!(%error, "the answer was not stored in the response cache"),
    }
}
