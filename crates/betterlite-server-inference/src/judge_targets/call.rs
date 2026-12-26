use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Number;

use crate::keyword_arguments::{RepeatedKeyword, keyword_arguments};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JudgeCall {
    pub model: String,
    pub messages: Vec<Json>,
    pub num_retries: u32,
    // LiteLLM passes no fallbacks argument on the SDK path, so None omits it instead of sending an empty list
    pub fallbacks: Option<Vec<Json>>,
    pub drop_params: bool,
    pub params: IndexMap<String, Json>,
}

impl JudgeCall {
    // judge_acompletion's keywords on both arms: model, messages, num_retries, fallbacks when held, drop_params, then **params
    pub fn arguments(self) -> Result<IndexMap<String, Json>, RepeatedKeyword> {
        let mut fixed = IndexMap::from([
            (String::from("model"), Json::Text(self.model)),
            (String::from("messages"), Json::List(self.messages)),
            (
                String::from("num_retries"),
                Json::Number(Number::from(self.num_retries)),
            ),
        ]);
        if let Some(fallbacks) = self.fallbacks {
            fixed.insert(String::from("fallbacks"), Json::List(fallbacks));
        }
        fixed.insert(String::from("drop_params"), Json::Bool(self.drop_params));
        keyword_arguments(fixed, self.params)
    }
}
