use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::key_fields::decode::TypedValue;
use betterlite_server::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server::key_rotation_write::error::TokenError;
use betterlite_server::key_rotation_write::token::{
    CustomKeyPolicy, KeyLengths, RandomSource, get_new_token,
};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    steps: Vec<Step>,
}

// one get_new_token call: the body, the pinned lengths, the policy verdict and the random byte
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Step {
    data: Option<TypedValue>,
    minimum_custom_key_length: i64,
    generated_key_length: i64,
    random_byte: u8,
    disable_custom_api_keys: bool,
}

#[derive(Debug, Serialize)]
struct StepResult {
    token: Option<String>,
    status: Option<u16>,
    detail: Option<String>,
}

// the custom-key policy result this case injects; the production impl reads KeyAccessSettings
struct CasePolicy {
    disabled: bool,
}

impl CustomKeyPolicy for CasePolicy {
    fn check(&self, new_key: Option<&SecretString>) -> Result<(), TokenError> {
        if self.disabled && new_key.is_some() {
            return Err(TokenError::CustomKeyDisabled);
        }
        Ok(())
    }
}

struct FixedRandom {
    byte: u8,
}

impl RandomSource for FixedRandom {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        bytes.fill(self.byte);
        Ok(())
    }
}

impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let mut results = Vec::with_capacity(input.steps.len());
        for step in &input.steps {
            results.push(step.result()?);
        }
        Ok(serde_json::to_value(results)?)
    }
}

impl Step {
    fn result(&self) -> Result<StepResult, Box<HelperError>> {
        let data = match &self.data {
            Some(value) => Some(RegenerateKeyRequest::read(value).or_value_error()?),
            None => None,
        };
        let lengths = KeyLengths {
            minimum_custom_key_length: self.minimum_custom_key_length,
            generated_key_length: self.generated_key_length,
        };
        let policy = CasePolicy {
            disabled: self.disable_custom_api_keys,
        };
        let randomness = FixedRandom {
            byte: self.random_byte,
        };
        Ok(
            match get_new_token(data.as_ref(), &policy, &lengths, &randomness) {
                Ok(token) => StepResult {
                    token: Some(token.expose_secret().to_owned()),
                    status: None,
                    detail: None,
                },
                Err(error) => match error.http_failure() {
                    None => StepResult {
                        token: None,
                        status: None,
                        detail: None,
                    },
                    Some(http) => StepResult {
                        token: None,
                        status: Some(http.status.as_u16()),
                        detail: error_detail(&http.detail),
                    },
                },
            },
        )
    }
}
fn error_detail(detail: &JsonData) -> Option<String> {
    let JsonData::Object(fields) = detail else {
        return None;
    };
    let Some(JsonData::String(text)) = fields.get("error") else {
        return None;
    };
    Some(text.to_owned())
}
