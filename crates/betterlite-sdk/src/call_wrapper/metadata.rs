use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::ports::CallTimes;
use super::state::LoggingHandle;
use crate::call_setup::RequestMap;

const HIDDEN_PARAMS: &str = "_hidden_params";

// the call an answer came from: its logging object when one exists, the request the deployment saw, and the answer the cost is read from
pub struct MetadataUpdate<'update> {
    pub logging: Option<&'update LoggingHandle>,
    pub call_type: &'update str,
    pub model: Option<&'update str>,
    pub request: &'update RequestMap,
    pub times: CallTimes,
    // the answer without its _hidden_params, None for a stream's seed
    pub answer: Option<&'update Json>,
}

// B004's update_response_metadata: `hidden` is the answer's _hidden_params, None for a result without them; pricing the answer awaits the cost calculator
#[async_trait]
pub trait ResponseMetadataUpdater: Send + Sync {
    async fn update(&self, hidden: Option<&mut JsonObject>, update: MetadataUpdate<'_>);
}

// ResponseMetadata(result): the answer's _hidden_params, a null one as {}, is lifted out while the port reads the answer beside it
pub async fn update_answer(
    port: &dyn ResponseMetadataUpdater,
    body: &mut Json,
    update: MetadataUpdate<'_>,
) {
    let lifted = match body {
        Json::Object(fields) => fields.shift_remove_full(HIDDEN_PARAMS),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    };
    let Some((index, name, value)) = lifted else {
        port.update(None, update).await;
        return;
    };
    let mut hidden = match value {
        Json::Object(hidden) => hidden,
        Json::Null => JsonObject::new(),
        // a hidden params value that is neither a dict nor None takes none of LiteLLM's updates
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            put_back(body, index, name, value);
            return;
        }
    };
    let answer = MetadataUpdate {
        answer: Some(&*body),
        ..update
    };
    port.update(Some(&mut hidden), answer).await;
    put_back(body, index, name, Json::Object(hidden));
}

fn put_back(body: &mut Json, index: usize, name: String, value: Json) {
    if let Json::Object(fields) = body {
        fields.shift_insert(index, name, value);
    }
}
