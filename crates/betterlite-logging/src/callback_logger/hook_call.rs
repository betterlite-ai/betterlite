use betterlite_models::decisions::Json;
use indexmap::IndexMap;

// what LiteLLM hands logging_hook: the model_call_details, the result later callbacks receive, and the call type
pub struct LoggingHookCall<'call> {
    pub kwargs: &'call mut IndexMap<String, Json>,
    pub result: &'call mut Json,
    pub call_type: &'call str,
}
