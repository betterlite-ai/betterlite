use crate::adaptive_classification::request_type::RequestType;

// LiteLLM's StateKey: the compound primary key of LiteLLM_AdaptiveRouterState.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StateKey {
    pub router_name: String,
    pub request_type: RequestType,
    pub model_name: String,
}

impl StateKey {
    #[must_use]
    pub fn new(router_name: &str, request_type: RequestType, model_name: &str) -> Self {
        Self {
            router_name: router_name.to_owned(),
            request_type,
            model_name: model_name.to_owned(),
        }
    }
}

// LiteLLM's SessionKey: the compound primary key of LiteLLM_AdaptiveRouterSession.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionKey {
    pub session_id: String,
    pub router_name: String,
    pub model_name: String,
}

impl SessionKey {
    #[must_use]
    pub fn new(session_id: &str, router_name: &str, model_name: &str) -> Self {
        Self {
            session_id: session_id.to_owned(),
            router_name: router_name.to_owned(),
            model_name: model_name.to_owned(),
        }
    }
}
