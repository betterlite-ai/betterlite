use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use thiserror::Error;

// the bound betterlite adds at this parser boundary; LiteLLM hands the bytes to pydantic unbounded
pub const MAX_VERDICT_BYTES: usize = 1_048_576;

// JevChoiceQuestion.type and JevChoiceAnswer.type are the literal "choice"
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceType {
    #[default]
    Choice,
}

// JevChoiceQuestion: the one question a JEV request asks
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevChoiceQuestion {
    #[serde(rename = "type", default)]
    pub kind: ChoiceType,
    pub instructions: String,
    pub criteria: IndexMap<String, String>,
}

// JevSystemOneRequest: the System One body the direct endpoint receives
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevSystemOneRequest {
    pub state: String,
    pub model: String,
    pub questions: IndexMap<String, JevChoiceQuestion>,
}

// JevChoiceAnswer: a probability and a confidence, both in [0, 1]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevChoiceAnswer {
    #[serde(rename = "type")]
    pub kind: ChoiceType,
    pub choice: String,
    pub probabilities: IndexMap<String, f64>,
    pub confidence: f64,
}

// JevUsage: absent token counts read as zero and negatives are invalid
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct JevUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

// JevSystemOneResponse: the untrusted verdict, still unchecked until parse_verdict validates it
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevSystemOneResponse {
    #[serde(default)]
    pub model: Option<String>,
    pub answers: IndexMap<String, JevChoiceAnswer>,
    #[serde(default)]
    pub classifier_cost: Option<f64>,
    #[serde(default)]
    pub classifier_provider: Option<String>,
    #[serde(default)]
    pub usage: Option<JevUsage>,
}

#[derive(Debug, Error)]
pub enum VerdictError {
    #[error("the Jev response is {size} bytes, over the {limit}-byte limit")]
    TooLarge { size: usize, limit: usize },
    #[error("the Jev response is not valid JSON")]
    InvalidJson {
        #[source]
        source: serde_json::Error,
    },
    #[error("the Jev response field {field} is not valid")]
    InvalidField { field: &'static str },
}

// the typed parser every JEV verdict passes through, bounded before any decoding happens
pub fn parse_verdict(bytes: &[u8]) -> Result<JevSystemOneResponse, VerdictError> {
    if bytes.len() > MAX_VERDICT_BYTES {
        return Err(VerdictError::TooLarge {
            size: bytes.len(),
            limit: MAX_VERDICT_BYTES,
        });
    }
    let response: JevSystemOneResponse =
        serde_json::from_slice(bytes).map_err(|source| VerdictError::InvalidJson { source })?;
    validate(&response)?;
    Ok(response)
}

fn validate(response: &JevSystemOneResponse) -> Result<(), VerdictError> {
    if response
        .classifier_cost
        .is_some_and(|cost| !cost.is_finite())
    {
        return Err(VerdictError::InvalidField {
            field: "classifier_cost",
        });
    }
    if !response.answers.values().all(answer_is_valid) {
        return Err(VerdictError::InvalidField { field: "answers" });
    }
    Ok(())
}

// allow_inf_nan=False on JevChoiceAnswer: probabilities and the confidence are finite and within [0, 1]
fn answer_is_valid(answer: &JevChoiceAnswer) -> bool {
    (0.0_f64..=1.0_f64).contains(&answer.confidence)
        && answer
            .probabilities
            .values()
            .all(|probability| (0.0_f64..=1.0_f64).contains(probability))
}

// build_jev_request: the system prompt is folded into the state rather than sent separately
#[must_use]
pub fn build_jev_request(
    prompt: &str,
    system_prompt: Option<&str>,
    model: &str,
    instructions: &str,
    criteria: IndexMap<String, String>,
) -> JevSystemOneRequest {
    let state = system_prompt.map_or_else(
        || prompt.to_owned(),
        |system| format!("System prompt:\n{system}\n\nRequest:\n{prompt}"),
    );
    let question = JevChoiceQuestion {
        kind: ChoiceType::Choice,
        instructions: instructions.to_owned(),
        criteria,
    };
    let questions = IndexMap::from([("tier".to_owned(), question)]);
    JevSystemOneRequest {
        state,
        model: model.to_owned(),
        questions,
    }
}
