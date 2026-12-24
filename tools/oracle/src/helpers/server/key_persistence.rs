use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_secrets::error::SecretError;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, NonceSource, StoredCipher};
use betterlite_server_ops::key_persistence::metadata::{MetadataLimits, metadata_json_with_limits};
use secrecy::SecretString;
use serde::Deserialize;

const PREFIX: &str = "litellm_enc::";
const MASKED: &str = "litellm_enc::<masked>";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MetadataInput {
    salt_key: String,
    metadata: Option<BTreeMap<String, JsonData>>,
    model_rpm_limit: Option<BTreeMap<String, JsonData>>,
    model_tpm_limit: Option<BTreeMap<String, JsonData>>,
    mcp_rpm_limit: Option<BTreeMap<String, i64>>,
    tag_rpm_limit: Option<BTreeMap<String, i64>>,
    guardrails: Option<Vec<String>>,
    policies: Option<Vec<String>>,
    prompts: Option<Vec<String>>,
}

// one fixed nonce keeps a case's ciphertext stable; LiteLLM draws a random one, so the ciphertext is masked below
struct FixedNonces;

impl NonceSource for FixedNonces {
    fn fill(&self, nonce: &mut [u8]) -> Result<(), SecretError> {
        nonce.fill(7_u8);
        Ok(())
    }
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = MetadataInput;

    fn run(input: &Self::Input) -> HelperResult {
        let cipher = StoredCipher {
            settings: CipherSettings {
                signing_key: Some(SecretString::from(input.salt_key.clone())),
                algorithm: Algorithm::XSalsa20Poly1305,
            },
            nonces: FixedNonces,
            diagnostics: TracingDiagnostics,
        };
        let limits = MetadataLimits {
            model_rpm_limit: input.model_rpm_limit.as_ref(),
            model_tpm_limit: input.model_tpm_limit.as_ref(),
            mcp_rpm_limit: input.mcp_rpm_limit.as_ref(),
            tag_rpm_limit: input.tag_rpm_limit.as_ref(),
            guardrails: input.guardrails.as_deref(),
            policies: input.policies.as_deref(),
            prompts: input.prompts.as_deref(),
        };
        let text =
            metadata_json_with_limits(input.metadata.as_ref(), limits, &cipher).or_value_error()?;
        serde_json::from_str(&masked(&text)).or_value_error()
    }
}

// both sides replace each prefixed ciphertext with one marker, so a case compares encryption's presence
fn masked(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(PREFIX) {
        let (head, prefixed) = rest.split_at(start);
        out.push_str(head);
        out.push_str(MASKED);
        let (_, ciphertext) = prefixed.split_at(PREFIX.len());
        let end = ciphertext
            .find(|character: char| {
                !character.is_ascii_alphanumeric()
                    && !matches!(character, '+' | '/' | '=' | '-' | '_')
            })
            .unwrap_or(ciphertext.len());
        let (_, remainder) = ciphertext.split_at(end);
        rest = remainder;
    }
    out.push_str(rest);
    out
}
