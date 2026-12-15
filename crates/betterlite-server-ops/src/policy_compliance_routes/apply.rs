use std::collections::BTreeSet;
use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::rows::GuardrailRows;
use betterlite_policy::inheritance::resolve_policy_guardrails;
use betterlite_server_guardrails::guardrail_dispatch::classes::GuardrailClasses;
use betterlite_server_guardrails::guardrail_dispatch::live::LiveGuardrail;
use serde::Serialize;

use super::request::TestPoliciesRequest;
use super::routes::ComplianceState;

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct GuardrailErrorEntry {
    pub guardrail_name: String,
    pub message: String,
}

#[derive(Debug, Serialize)]
pub struct ApplyPoliciesResult {
    pub inputs: GuardrailApiInputs,
    pub guardrail_errors: Vec<GuardrailErrorEntry>,
}

pub enum ApplyOutcome {
    NotFound,
    NoApplyGuardrail,
    Done(Result<GuardrailApiInputs, GuardrailFailure>),
}

#[async_trait]
pub trait ComplianceGuardrails: Send + Sync {
    async fn apply(
        &self,
        name: &str,
        inputs: &GuardrailApiInputs,
        data: &mut Object,
        kind: GuardrailInputType,
    ) -> ApplyOutcome;
}

#[async_trait]
impl<Rows: GuardrailRows + 'static> ComplianceGuardrails for GuardrailClasses<Rows> {
    async fn apply(
        &self,
        name: &str,
        inputs: &GuardrailApiInputs,
        data: &mut Object,
        kind: GuardrailInputType,
    ) -> ApplyOutcome {
        let Some(live) = self.by_name(name).await else {
            return ApplyOutcome::NotFound;
        };
        apply_live(&live, inputs, data, kind).await
    }
}

pub(super) async fn apply_live(
    live: &LiveGuardrail,
    inputs: &GuardrailApiInputs,
    data: &mut Object,
    kind: GuardrailInputType,
) -> ApplyOutcome {
    if !live.overrides().apply_guardrail {
        return ApplyOutcome::NoApplyGuardrail;
    }
    ApplyOutcome::Done(live.apply_guardrail(inputs.clone(), data, kind, None).await)
}

impl ComplianceState {
    fn guardrail_names(&self, request: &TestPoliciesRequest) -> BTreeSet<String> {
        let mut names = request
            .guardrail_names
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        if request.policy_names.is_empty() {
            return names;
        }
        let registry = self.policies.lock().unwrap_or_else(PoisonError::into_inner);
        if !registry.initialized {
            tracing::debug!(
                "apply_policies: policy engine not initialized, skipping policy-resolved guardrails"
            );
            return names;
        }
        for policy in &request.policy_names {
            let resolved = resolve_policy_guardrails(policy, &registry.policies, None);
            names.extend(resolved.guardrails);
        }
        names
    }

    pub async fn apply_policies(
        &self,
        request: &TestPoliciesRequest,
        mut inputs: GuardrailApiInputs,
    ) -> ApplyPoliciesResult {
        let mut guardrail_errors = Vec::new();
        let names = self.guardrail_names(request);
        if names.is_empty() {
            return ApplyPoliciesResult {
                inputs,
                guardrail_errors,
            };
        }
        let mut data = request.request_data.clone();
        for name in names {
            let outcome = self
                .guardrails
                .apply(&name, &inputs, &mut data, request.input_type)
                .await;
            match outcome {
                ApplyOutcome::NotFound => {
                    tracing::debug!("apply_policies: guardrail '{name}' not found, skipping");
                }
                ApplyOutcome::NoApplyGuardrail => tracing::debug!(
                    "apply_policies: guardrail '{name}' has no apply_guardrail, skipping"
                ),
                ApplyOutcome::Done(Ok(updated)) => inputs = updated,
                ApplyOutcome::Done(Err(failure)) => {
                    let message = failure.to_string();
                    tracing::debug!("apply_policies: guardrail '{name}' failed: {message}");
                    guardrail_errors.push(GuardrailErrorEntry {
                        guardrail_name: name,
                        message,
                    });
                }
            }
        }
        ApplyPoliciesResult {
            inputs,
            guardrail_errors,
        }
    }
}
