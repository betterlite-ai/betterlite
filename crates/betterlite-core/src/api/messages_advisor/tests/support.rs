use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_http::user_url::error::{SsrfError, UserUrlError};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use crate::api::messages_advisor::credentials::{AdvisorUrlError, AdvisorUrlValidation};
use crate::api::messages_advisor::error::raised;
use crate::api::messages_advisor::handler::AdvisorOrchestrationHandler;
use crate::api::messages_advisor::settings::{AdvisorFlag, AdvisorSettings};
use crate::api::messages_advisor::sub_call::{AdvisorRequestIds, AdvisorSubCall, AdvisorSubCalls};
use crate::api::messages_native_execute::error::MessagesExecuteError;
use crate::api::messages_native_execute::seams::{ADVISOR_TOOL_TYPE, InterceptorRequest};

#[derive(Clone)]
pub(super) enum Answer {
    Response(Json),
}

pub(super) struct Harness {
    serves: bool,
    validation_error: Mutex<Option<AdvisorUrlError>>,
    executor: Mutex<VecDeque<Answer>>,
    advisor: Mutex<VecDeque<Answer>>,
    calls: Mutex<Vec<Recorded>>,
    validated: Mutex<Vec<String>>,
}

impl Harness {
    pub(super) fn with_answers(executor: Vec<Answer>, advisor: Vec<Answer>) -> Self {
        Self {
            serves: false,
            validation_error: Mutex::new(None),
            executor: Mutex::new(VecDeque::from(executor)),
            advisor: Mutex::new(VecDeque::from(advisor)),
            calls: Mutex::new(Vec::new()),
            validated: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn with_serves(mut self, serves: bool) -> Self {
        self.serves = serves;
        self
    }

    pub(super) fn with_validation_error(mut self, error: SsrfError) -> Self {
        self.validation_error = Mutex::new(Some(AdvisorUrlError::from(UserUrlError::from(error))));
        self
    }

    pub(super) fn calls(&self) -> Vec<Recorded> {
        self.calls.lock().unwrap().clone()
    }

    pub(super) fn validated(&self) -> Vec<String> {
        self.validated.lock().unwrap().clone()
    }
}

#[async_trait]
impl AdvisorSubCalls for Harness {
    fn serves(&self, _model: &str) -> bool {
        self.serves
    }

    async fn executor(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.calls
            .lock()
            .unwrap()
            .push(Recorded::new("executor", &call));
        next_answer(&self.executor)
    }

    async fn routed(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.calls
            .lock()
            .unwrap()
            .push(Recorded::new("advisor_routed", &call));
        next_answer(&self.advisor)
    }

    async fn direct(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.calls
            .lock()
            .unwrap()
            .push(Recorded::new("advisor", &call));
        next_answer(&self.advisor)
    }
}

#[async_trait]
impl AdvisorUrlValidation for Harness {
    async fn check(&self, url: &str) -> Result<(), AdvisorUrlError> {
        self.validated.lock().unwrap().push(url.to_owned());
        let refused = self.validation_error.lock().unwrap().take();
        refused.map_or_else(|| Ok(()), Err)
    }

    fn enabled(&self, fixed: bool) -> bool {
        fixed
    }
}

fn next_answer(answers: &Mutex<VecDeque<Answer>>) -> Result<Json, MessagesExecuteError> {
    let popped = answers
        .lock()
        .map_err(|_poison| {
            raised(
                "InternalServerError",
                "the answer queue is poisoned".to_owned(),
            )
        })?
        .pop_front();
    match popped {
        Some(Answer::Response(value)) => Ok(value),
        None => Err(raised(
            "InternalServerError",
            "the script ran out of answers".to_owned(),
        )),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Recorded {
    pub(super) role: &'static str,
    pub(super) model: String,
    pub(super) messages: Vec<Json>,
    pub(super) tools: Option<Vec<Json>>,
    pub(super) stream: bool,
    pub(super) max_tokens: i64,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) api_key: Option<String>,
    pub(super) api_base: Option<String>,
    metadata: Json,
    pub(super) stop_sequences: Option<Json>,
    pub(super) system: Option<Json>,
    pub(super) temperature: Option<Json>,
    pub(super) thinking: Option<Json>,
    pub(super) tool_choice: Option<Json>,
    pub(super) top_k: Option<Json>,
    pub(super) top_p: Option<Json>,
    pub(super) kwargs: IndexMap<String, Json>,
}

impl Recorded {
    fn new(role: &'static str, call: &AdvisorSubCall<'_>) -> Self {
        Self {
            role,
            model: call.model.to_owned(),
            messages: call.messages.to_vec(),
            tools: call.tools.map(<[Json]>::to_vec),
            stream: call.stream,
            max_tokens: call.max_tokens,
            custom_llm_provider: call.custom_llm_provider.map(str::to_owned),
            api_key: call.api_key.map(|secret| secret.expose_secret().to_owned()),
            api_base: call.api_base.map(str::to_owned),
            metadata: call.metadata.clone(),
            stop_sequences: call.stop_sequences.cloned(),
            system: call.system.cloned(),
            temperature: call.temperature.cloned(),
            thinking: call.thinking.cloned(),
            tool_choice: call.tool_choice.cloned(),
            top_k: call.top_k.cloned(),
            top_p: call.top_p.cloned(),
            kwargs: call.kwargs.clone(),
        }
    }

    pub(super) fn metadata_field(&self, key: &str) -> Option<&Json> {
        match &self.metadata {
            Json::Object(fields) => fields.get(key),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
        }
    }
}

pub(super) struct Fixture {
    model: String,
    pub(super) messages: Vec<Json>,
    tools: Option<Vec<Json>>,
    pub(super) stream: bool,
    max_tokens: i64,
    custom_llm_provider: Option<String>,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    pub(super) metadata: Option<Json>,
    pub(super) stop_sequences: Option<Json>,
    pub(super) system: Option<Json>,
    pub(super) temperature: Option<Json>,
    pub(super) thinking: Option<Json>,
    pub(super) tool_choice: Option<Json>,
    pub(super) top_k: Option<Json>,
    pub(super) top_p: Option<Json>,
    pub(super) kwargs: IndexMap<String, Json>,
}

impl Fixture {
    pub(super) fn new(tools: Option<Vec<Json>>) -> Self {
        Self {
            model: "executor-1".to_owned(),
            messages: vec![json_value(r#"{"role":"user","content":"hi"}"#)],
            tools,
            stream: false,
            max_tokens: 1024,
            custom_llm_provider: None,
            api_key: None,
            api_base: None,
            metadata: None,
            stop_sequences: None,
            system: None,
            temperature: None,
            thinking: None,
            tool_choice: None,
            top_k: None,
            top_p: None,
            kwargs: IndexMap::new(),
        }
    }

    pub(super) fn interceptor_request(&self) -> InterceptorRequest<'_> {
        InterceptorRequest {
            model: &self.model,
            messages: &self.messages,
            tools: self.tools.as_deref(),
            stream: self.stream,
            max_tokens: self.max_tokens,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            api_key: self.api_key.as_ref(),
            api_base: self.api_base.as_deref(),
            metadata: self.metadata.as_ref(),
            stop_sequences: self.stop_sequences.as_ref(),
            system: self.system.as_ref(),
            temperature: self.temperature.as_ref(),
            thinking: self.thinking.as_ref(),
            tool_choice: self.tool_choice.as_ref(),
            top_k: self.top_k.as_ref(),
            top_p: self.top_p.as_ref(),
            kwargs: &self.kwargs,
        }
    }
}

pub(super) fn handler(
    harness: &Arc<Harness>,
    settings: AdvisorSettings,
) -> AdvisorOrchestrationHandler {
    let ids: AdvisorRequestIds = Arc::new(|| "generated-parent".to_owned());
    let transports = Arc::clone(harness);
    let url_validation = Arc::clone(harness);
    AdvisorOrchestrationHandler {
        settings,
        transports,
        ids,
        url_validation,
    }
}

pub(super) fn settings(allow_client_side_credentials: bool) -> AdvisorSettings {
    AdvisorSettings {
        allow_client_side_credentials,
        tls_verification_disabled: AdvisorFlag(false),
        user_url_validation: true,
    }
}

pub(super) fn object(pairs: Vec<(&str, Json)>) -> Json {
    Json::Object(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

pub(super) fn text_block(text: &str) -> Json {
    object(vec![
        ("type", Json::Text("text".to_owned())),
        ("text", Json::Text(text.to_owned())),
    ])
}

pub(super) fn advisor_tool(model: &str, max_uses: Option<i64>) -> Json {
    advisor_tool_with(model, max_uses, Vec::new())
}

pub(super) fn advisor_tool_with(
    model: &str,
    max_uses: Option<i64>,
    extra: Vec<(&str, Json)>,
) -> Json {
    let mut pairs = vec![
        ("type", Json::Text(ADVISOR_TOOL_TYPE.to_owned())),
        ("model", Json::Text(model.to_owned())),
    ];
    if let Some(limit) = max_uses {
        pairs.push(("max_uses", Json::Number(Number::from(limit))));
    }
    pairs.extend(extra);
    object(pairs)
}

pub(super) fn regular_tool() -> Json {
    object(vec![
        ("name", Json::Text("lookup".to_owned())),
        ("description", Json::Text("Look something up.".to_owned())),
        (
            "input_schema",
            object(vec![("type", Json::Text("object".to_owned()))]),
        ),
    ])
}

pub(super) fn custom_tool() -> Json {
    object(vec![
        ("type", Json::Text("custom".to_owned())),
        ("name", Json::Text("custom-thing".to_owned())),
    ])
}

pub(super) fn tool_use(id: &str, input: Option<Json>) -> Json {
    tool_use_named(id, "advisor", input)
}

pub(super) fn tool_use_named(id: &str, name: &str, input: Option<Json>) -> Json {
    let mut pairs = vec![
        ("type", Json::Text("tool_use".to_owned())),
        ("name", Json::Text(name.to_owned())),
        ("id", Json::Text(id.to_owned())),
    ];
    if let Some(arguments) = input {
        pairs.push(("input", arguments));
    }
    object(pairs)
}

pub(super) fn question_input(question: &str) -> Json {
    object(vec![("question", Json::Text(question.to_owned()))])
}

pub(super) fn response(content: Vec<Json>) -> Json {
    object(vec![
        ("id", Json::Text("msg-1".to_owned())),
        ("type", Json::Text("message".to_owned())),
        ("role", Json::Text("assistant".to_owned())),
        ("content", Json::List(content)),
    ])
}

pub(super) fn field<'value>(value: &'value Json, key: &str) -> Option<&'value Json> {
    match value {
        Json::Object(fields) => fields.get(key),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

pub(super) fn json_value(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

pub(super) fn raise_class(error: MessagesExecuteError) -> (String, String) {
    match error {
        MessagesExecuteError::Raised(exception) => (exception.class, exception.message),
        other @ (MessagesExecuteError::Transform(_)
        | MessagesExecuteError::FakeStream(_)
        | MessagesExecuteError::MissingAttribute { .. }
        | MessagesExecuteError::DuplicateKeyword { .. }
        | MessagesExecuteError::AdvisorNotBuilt
        | MessagesExecuteError::FieldType { .. }
        | MessagesExecuteError::Classified(_)) => {
            panic!("the advisor raises a Python exception, not {other}")
        }
    }
}

// The executor asks the advisor once, the advisor answers, the executor finishes.
pub(super) fn tool_loop_answers() -> (Vec<Answer>, Vec<Answer>, Json) {
    let first = response(vec![
        text_block("Let me ask."),
        tool_use("tu-1", Some(question_input("How?"))),
    ]);
    let last = response(vec![text_block("Done.")]);
    (
        vec![Answer::Response(first), Answer::Response(last.clone())],
        vec![Answer::Response(response(vec![
            text_block("Do X."),
            text_block("Then Y."),
        ]))],
        last,
    )
}
