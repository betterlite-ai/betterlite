use betterlite_models::decisions::Json;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::complexity_scoring::decision::RoutingDecisionCause;
use betterlite_router::jev_classifier::logging::JevLogRecord;
use betterlite_router::jev_classifier::transport::{JevCall, JevDispatch, JevHttpCall};
use betterlite_router::jev_classifier::verdict::{JevClassification, JevVerdict};
use betterlite_router::jev_classifier::wire::JevSystemOneRequest;
use betterlite_router::llm_classifier::outcome::ClassifierOutcome;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};

// the classification as the case reads it: a tier, a six-decimal score and cost, and its cause
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Outcome {
    tier: Option<String>,
    score: Option<String>,
    signals: Vec<String>,
    cause: Option<RoutingDecisionCause>,
    cost: Option<String>,
    cancelled: bool,
    verdict: Option<Verdict>,
}

impl Outcome {
    pub(super) fn cancelled() -> Self {
        Self {
            tier: None,
            score: None,
            signals: Vec::new(),
            cause: None,
            cost: None,
            cancelled: true,
            verdict: None,
        }
    }
}

// the JevVerdict the outcome carries: the chosen label, every probability and the attribution
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Verdict {
    label: String,
    probabilities: IndexMap<String, String>,
    confidence: String,
    model: String,
    cost: Option<String>,
    provider: String,
}

// the one transport call a step made, with the bearer token and body it carried
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CallOut {
    kind: String,
    url: Option<String>,
    authorization: Option<String>,
    model: Option<String>,
    state: Option<String>,
    questions: Json,
    timeout_millis: u64,
    metadata: Json,
    proxy_server_request: Json,
    turn_off_message_logging: Option<bool>,
    session_id: Option<String>,
    trace_id: Option<String>,
}

impl CallOut {
    fn empty(kind: &str) -> Self {
        Self {
            kind: kind.to_owned(),
            url: None,
            authorization: None,
            model: None,
            state: None,
            questions: Json::Null,
            timeout_millis: 0,
            metadata: Json::Null,
            proxy_server_request: Json::Null,
            turn_off_message_logging: None,
            session_id: None,
            trace_id: None,
        }
    }
}

// the attribution record the observer received, minus the two SystemTime instants
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct LogOut {
    model: String,
    message_content: String,
    call_type: String,
    function_id: String,
    trace_id: Option<String>,
    session_id: Option<String>,
    turn_off_message_logging: Option<bool>,
    metadata: Json,
    user: Option<String>,
    request_body_model: String,
    url_route: String,
    custom_llm_provider: String,
    response_model: Option<String>,
    status: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Fields {
    pub(super) outcomes: Vec<Outcome>,
    pub(super) calls: Vec<CallOut>,
    pub(super) logs: Vec<LogOut>,
}

pub(super) fn outcome_of(classification: &JevClassification) -> Outcome {
    let (tier, score, signals, cause, cost) = match &classification.outcome {
        ClassifierOutcome::Classified(classified) => (
            Some(classified.tier.name().to_owned()),
            classified.score.map(|score| format!("{score:.6}")),
            classified.signals.clone(),
            Some(classified.cause),
            classified.classifier_cost.map(|cost| format!("{cost:.6}")),
        ),
        ClassifierOutcome::DefaultModelFallback { signal } => (
            None,
            None,
            signal.iter().cloned().collect(),
            Some(RoutingDecisionCause::DefaultModelFallback),
            None,
        ),
    };
    Outcome {
        tier,
        score,
        signals,
        cause,
        cost,
        cancelled: false,
        verdict: classification.verdict.as_ref().map(verdict_of),
    }
}

fn verdict_of(verdict: &JevVerdict) -> Verdict {
    Verdict {
        label: verdict.label.clone(),
        probabilities: verdict
            .probabilities
            .iter()
            .map(|(label, probability)| (label.clone(), format!("{probability:.6}")))
            .collect(),
        confidence: format!("{:.6}", verdict.confidence),
        model: verdict.model.clone(),
        cost: verdict.cost.map(|cost| format!("{cost:.6}")),
        provider: verdict.provider.to_owned(),
    }
}

pub(super) fn call_out(call: JevCall<'_>) -> CallOut {
    match call {
        JevCall::Http(http) => http_call_out(http),
        JevCall::Decisions(dispatch) => dispatch_call_out(dispatch),
    }
}

fn http_call_out(call: &JevHttpCall) -> CallOut {
    let request = serde_json::from_slice::<JevSystemOneRequest>(&call.body).ok();
    let mut out = CallOut::empty("http");
    out.url = Some(call.url.clone());
    out.authorization = Some(call.authorization.expose_secret().to_owned());
    out.model = request.as_ref().map(|request| request.model.clone());
    out.state = request.as_ref().map(|request| request.state.clone());
    out.questions = request
        .as_ref()
        .map_or(Json::Null, |request| json_of(&request.questions));
    out.timeout_millis = u64::try_from(call.timeout.as_millis()).unwrap_or(u64::MAX);
    out
}

fn dispatch_call_out(dispatch: &JevDispatch) -> CallOut {
    let mut out = CallOut::empty("deployment");
    out.model = Some(dispatch.model.clone());
    out.state = Some(dispatch.state.clone());
    out.questions = json_of(&dispatch.questions);
    out.timeout_millis = u64::try_from(dispatch.timeout.as_millis()).unwrap_or(u64::MAX);
    out.metadata = Json::Object(dispatch.metadata.clone());
    out.proxy_server_request = dispatch.proxy_server_request.clone();
    out.turn_off_message_logging = dispatch.turn_off_message_logging;
    out.session_id = session_field(&dispatch.session, "litellm_session_id");
    out.trace_id = session_field(&dispatch.session, "litellm_trace_id");
    out
}

pub(super) fn log_out(record: &JevLogRecord) -> LogOut {
    LogOut {
        model: record.model.clone(),
        message_content: record.message_content.clone(),
        call_type: record.call_type.to_owned(),
        function_id: record.function_id.to_owned(),
        trace_id: record.trace_id.clone(),
        session_id: record.session_id.clone(),
        turn_off_message_logging: record.turn_off_message_logging,
        metadata: Json::Object(record.metadata.clone()),
        user: record.user.clone(),
        request_body_model: record.request_body_model.clone(),
        url_route: record.url_route.clone(),
        custom_llm_provider: record.custom_llm_provider.to_owned(),
        response_model: record.response_model.clone(),
        status: record.status,
    }
}

fn session_field(kwargs: &RequestKwargs, key: &str) -> Option<String> {
    let Some(Json::Text(text)) = kwargs.get(key) else {
        return None;
    };
    Some(text.clone())
}

fn json_of<T>(value: &T) -> Json
where
    T: Serialize,
{
    serde_json::to_string(value)
        .ok()
        .and_then(|text| serde_json::from_str::<Json>(&text).ok())
        .unwrap_or(Json::Null)
}
