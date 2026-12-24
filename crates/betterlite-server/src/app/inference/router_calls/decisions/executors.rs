use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_core::decisions::{DecisionsArgs, DecisionsEntryError};
use betterlite_core::routes::CallType;
use betterlite_core::systemone::SystemOneArgs;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::openai::DecisionResponse;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError};
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::ServerDecisions;

const MODEL: &str = "model";
const INPUT: &str = "input";
const STATE: &str = "state";
const QUESTIONS: &str = "questions";
const SAFETY_IDENTIFIER: &str = "safety_identifier";
const API_KEY: &str = "api_key";
const API_BASE: &str = "api_base";
const TIMEOUT: &str = "timeout";
const CUSTOM_LLM_PROVIDER: &str = "custom_llm_provider";
const EXTRA_HEADERS: &str = "extra_headers";
const TEXT: &str = "a string";
const SECONDS: &str = "a non-negative, finite number of seconds";
const HEADERS: &str = "a map of header names to strings";

// The two call types factory_function builds over litellm.adecisions and litellm.asystemone
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionCall {
    Decisions,
    SystemOne,
}

// factory_function's adecisions or asystemone, with the server's one decisions client as the callable
pub struct DecisionsExecutor {
    pub decisions: Arc<ServerDecisions>,
    pub kind: DecisionCall,
}

#[must_use]
pub fn decisions_executors(
    decisions: &Arc<ServerDecisions>,
) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    [
        (DecisionCall::Decisions, CallType::Adecisions),
        (DecisionCall::SystemOne, CallType::Asystemone),
    ]
    .into_iter()
    .map(|(kind, call_type)| {
        let executor: Arc<dyn GenericCallExecutor> = Arc::new(DecisionsExecutor {
            decisions: Arc::clone(decisions),
            kind,
        });
        (String::from(<&str>::from(call_type)), executor)
    })
    .collect()
}

#[async_trait]
impl GenericCallExecutor for DecisionsExecutor {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let failed = |error: DecisionsEntryError| GenericError::from(error.class());
        let body = match self.kind {
            DecisionCall::Decisions => {
                let args = decisions_args(request.args, INPUT)?;
                let output = Box::pin(self.decisions.send(args, None))
                    .await
                    .map_err(failed)?;
                output_json(&output)?
            }
            DecisionCall::SystemOne => {
                let args = systemone_args(request.args)?;
                let response = Box::pin(self.decisions.send(args, None))
                    .await
                    .map_err(failed)?;
                response_json(&response)?
            }
        };
        Ok(GenericOutcome::Json(body))
    }
}

// The adecisions call's answer read back into the OpenAI response response_json wrote, so the shape is written and read here
pub fn openai_decision(outcome: GenericOutcome) -> Result<DecisionResponse, GenericError> {
    match outcome {
        GenericOutcome::Json(body) => serde_json::to_vec(&body)
            .and_then(|bytes| serde_json::from_slice(&bytes))
            .map_err(|error| {
                GenericError::from(plain_error(&format!(
                    "the adecisions answer is not an OpenAI decision response: {error}"
                )))
            }),
        GenericOutcome::Bytes(_) | GenericOutcome::Stream(_) | GenericOutcome::Http(_) => Err(
            GenericError::from(plain_error("the adecisions call answered no JSON body")),
        ),
    }
}

// Either request format answers a response object the route hands on as it is
fn output_json(output: &DecisionsOutput) -> Result<Json, GenericError> {
    match output {
        DecisionsOutput::SystemOne(response) => response_json(response),
        DecisionsOutput::OpenAi(response) => response_json(response),
    }
}

// The response the way the decisions routes answer it; serde skips the hidden params, which those routes read apart
fn response_json<Response>(response: &Response) -> Result<Json, GenericError>
where
    Response: Serialize,
{
    serde_json::to_vec(response)
        .and_then(|bytes| serde_json::from_slice(&bytes))
        .map_err(|error| {
            GenericError::from(plain_error(&format!(
                "the decisions response does not convert to JSON: {error}"
            )))
        })
}

// litellm.adecisions' parameters bound from the merged dict as Python binds keyword arguments; asystemone names its content state
fn decisions_args(mut args: RequestMap, content: &str) -> Result<DecisionsArgs, GenericError> {
    let model =
        named::<String>(&mut args, MODEL, TEXT)?.ok_or_else(|| argument_error(MODEL, TEXT))?;
    let timeout = named::<f64>(&mut args, TIMEOUT, SECONDS)?
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|_error| argument_error(TIMEOUT, SECONDS))?;
    Ok(DecisionsArgs {
        model,
        input: args
            .shift_remove(content)
            .filter(|value| *value != Json::Null),
        questions: args
            .shift_remove(QUESTIONS)
            .filter(|value| *value != Json::Null),
        safety_identifier: named(&mut args, SAFETY_IDENTIFIER, TEXT)?,
        api_key: named(&mut args, API_KEY, TEXT)?,
        api_base: named(&mut args, API_BASE, TEXT)?,
        timeout,
        custom_llm_provider: named(&mut args, CUSTOM_LLM_PROVIDER, TEXT)?,
        extra_headers: named(&mut args, EXTRA_HEADERS, HEADERS)?,
        kwargs: args,
    })
}

// One named parameter out of the dict; absent or None takes the signature's default of None
fn named<Target>(
    args: &mut RequestMap,
    key: &'static str,
    expected: &'static str,
) -> Result<Option<Target>, GenericError>
where
    Target: DeserializeOwned,
{
    let Some(given) = args.shift_remove(key) else {
        return Ok(None);
    };
    serde_json::to_vec(&given)
        .and_then(|bytes| serde_json::from_slice::<Option<Target>>(&bytes))
        .map_err(|_error| argument_error(key, expected))
}

fn argument_error(key: &str, expected: &'static str) -> GenericError {
    GenericError::from(FailureCause::Argument {
        key: key.to_owned(),
        expected,
    })
}

// litellm.asystemone names its content state where litellm.adecisions names it input, and the rest match
fn systemone_args(args: RequestMap) -> Result<SystemOneArgs, GenericError> {
    let DecisionsArgs {
        model,
        input,
        questions,
        safety_identifier,
        api_key,
        api_base,
        timeout,
        custom_llm_provider,
        extra_headers,
        kwargs,
    } = decisions_args(args, STATE)?;
    Ok(SystemOneArgs {
        model,
        state: input,
        questions,
        safety_identifier,
        api_key,
        api_base,
        timeout,
        custom_llm_provider,
        extra_headers,
        kwargs,
    })
}
