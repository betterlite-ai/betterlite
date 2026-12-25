use std::time::Duration;

use betterlite_cache::replay::{
    CacheHitMetadata, CachedDict, ReplayConversions, ReplayError, Replayed, ReplayedBy,
    ResponseKind, TranscriptionHidden,
};
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::api::messages_stream_restamp::replay::get_cached_stream_events;
use betterlite_core::caching::lookup::json::cache_value_json;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

mod chunks;

// a converted cache hit: the body a call answers, or the chunks a stream replays, and the hidden params the route reads
pub(crate) struct CachedAnswer {
    pub(crate) shape: AnswerShape,
    pub(crate) hidden: JsonObject,
}

pub(crate) enum AnswerShape {
    Body(JsonObject),
    Chunks(Vec<JsonObject>),
    Events(Vec<String>),
}

// the gateway's side of B4302's replay: cached dicts become the JSON the routes answer with
pub(crate) struct GatewayReplay;

impl CacheHitMetadata for CachedAnswer {
    fn set_cache_hit(&mut self) {
        self.hidden.insert("cache_hit".to_owned(), Json::Bool(true));
    }
}

fn body_of(cached: &CachedDict) -> Result<JsonObject, ReplayError> {
    match cache_value_json(&CacheValue::Object(cached.clone())) {
        Json::Object(body) => Ok(body),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            Err(ReplayError::Shape {
                expected: "JSON object",
            })
        }
    }
}

impl ReplayConversions for GatewayReplay {
    type Response = CachedAnswer;

    fn model_response(
        &self,
        cached: &CachedDict,
        _kind: ResponseKind,
    ) -> Result<CachedAnswer, ReplayError> {
        Ok(CachedAnswer {
            shape: AnswerShape::Body(body_of(cached)?),
            hidden: JsonObject::new(),
        })
    }

    fn transcription_response(
        &self,
        cached: &CachedDict,
        hidden: &TranscriptionHidden<'_>,
    ) -> Result<CachedAnswer, ReplayError> {
        let mut answer = CachedAnswer {
            shape: AnswerShape::Body(body_of(cached)?),
            hidden: JsonObject::new(),
        };
        answer
            .hidden
            .insert("model".to_owned(), Json::Text(hidden.model.to_owned()));
        let provider = hidden
            .custom_llm_provider
            .map_or(Json::Null, |name| Json::Text(name.to_owned()));
        answer
            .hidden
            .insert("custom_llm_provider".to_owned(), provider);
        answer
            .hidden
            .insert("cache_hit".to_owned(), Json::Bool(hidden.cache_hit));
        Ok(answer)
    }

    fn responses_response(&self, cached: &CachedDict) -> Result<CachedAnswer, ReplayError> {
        Ok(CachedAnswer {
            shape: AnswerShape::Body(body_of(cached)?),
            hidden: JsonObject::new(),
        })
    }

    // CachedResponsesAPIStreamingIterator replays the stored response, so the Responses route streams its synthetic events
    fn responses_stream(
        &self,
        response: CachedAnswer,
        _call_type: CachingSupportedCallType,
    ) -> Result<CachedAnswer, ReplayError> {
        Ok(response)
    }

    // convert_cached_anthropic_messages_result: stored stream events replay as B980's cached stream, any other dict goes out as stored
    fn anthropic_messages_stream(
        &self,
        cached: &CachedDict,
    ) -> Result<Option<CachedAnswer>, ReplayError> {
        let events = get_cached_stream_events(cached).map_err(|_undecoded| ReplayError::Shape {
            expected: "UTF-8 cached stream events",
        })?;
        Ok(events.map(|replayed| CachedAnswer {
            shape: AnswerShape::Events(replayed),
            hidden: JsonObject::new(),
        }))
    }

    fn stream_wrapper(
        &self,
        cached: &CachedDict,
        _asynchronous: bool,
        _model: &str,
        _custom_llm_provider: &str,
    ) -> Result<CachedAnswer, ReplayError> {
        let chunks = chunks::replay_chunks(&body_of(cached)?)?;
        Ok(CachedAnswer {
            shape: AnswerShape::Chunks(chunks),
            hidden: JsonObject::new(),
        })
    }

    // update_response_metadata's _response_ms; the routes stamp the deployment's own headers on every answer
    fn update_response_metadata(
        &self,
        result: &mut ReplayedBy<Self>,
        _model: &str,
        elapsed: Duration,
    ) {
        let millis = Number::from_f64(elapsed.as_secs_f64().mul_add(1000.0_f64, 0.0_f64))
            .map_or(Json::Null, Json::Number);
        match result {
            Replayed::Response(_, answer)
            | Replayed::Transcription(answer)
            | Replayed::Responses(answer)
            | Replayed::Stream(answer)
            | Replayed::ResponsesStream(answer)
            | Replayed::MessagesStream(answer) => {
                answer.hidden.insert("_response_ms".to_owned(), millis);
            }
            Replayed::Unchanged(_) => {}
        }
    }
}
