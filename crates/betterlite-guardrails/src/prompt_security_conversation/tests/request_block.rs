#![cfg(test)]

use super::support::fixture;
use crate::generic_guardrail_contracts::GuardrailInputType::Request;
use crate::guardrail_base::failure::GuardrailFailure;

#[tokio::test]
async fn reports_violations_in_order() {
    let mock =
        fixture(r#"{"result":{"prompt":{"action":"block","violations":["PII","secret"]}}}"#).await;
    let error = mock
        .scan(Request, r#"{"texts":["question"]}"#)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        GuardrailFailure::Http {
            status: 400,
            detail: "Blocked by Prompt Security, Violations: PII, secret".to_owned()
        }
    );
}
