mod tests;

use super::{capability_forecast, two_solver_classifier};
use betterlite_config::sections::tier_definitions::Config;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json;
use betterlite_router::{
    capability_classifier::validation::{validate_prompt_policy, validate_tiers},
    strategy_registration::error::RegistrationError,
    tier_definitions::{
        checks::{ClassifierFallback, ClassifierKind, TierChecks},
        model::TierSet,
    },
    two_solver_classifier::validation::{RouterInputs, validate_router},
};
use betterlite_server_inference::auto_router_preview::decision::DecisionError as Error;
use betterlite_server_inference::auto_router_preview::{self, Request};
use betterlite_server_management::member_router_writes::body::text;

pub fn route_probe(bytes: &[u8]) -> Result<Request, Error> {
    let mut request = auto_router_preview::route_probe(bytes)?;
    policy(&mut request)?;
    Ok(request)
}

pub(crate) fn policy(request: &mut Request) -> Result<(), Error> {
    let Some(solver) = request.solver.take() else {
        return Ok(());
    };
    let fields = request.fields();
    let declared: Config = transcode(&fields).map_err(Error::Tier)?;
    let tiers = TierSet::resolve(&declared, &TierChecks::default())?;
    let prompt = text(fields.get("classification_prompt"));
    let examples = text(fields.get("classification_examples"));
    let classifier = &solver.classifier;
    let fallback = ClassifierFallback::from(classifier.classifier_fallback);
    let llm = classifier.classifier_llm_config.as_ref();
    let check = || -> Result<(), RegistrationError> {
        validate_prompt_policy(llm, prompt, examples, fallback)?;
        if let Some(input) = &solver.capability {
            validate_tiers(&capability_forecast::router_config(input)?, &tiers)?;
        }
        if let Some(input) = &solver.v2 {
            let params = RouterInputs {
                classifier_type: ClassifierKind::LlmV2,
                classifier_fallback: fallback,
                adaptive: fields.get("adaptive") == Some(&Json::Bool(true)),
                classification_prompt: prompt,
                classification_examples: examples,
                classifier_prompt_override: false,
                tiers: &tiers,
            };
            let checked = two_solver_classifier::router_config(input)?;
            validate_router(Some(&checked), &params)?;
        }
        Ok(())
    };
    check().map_err(|cause| Error::Policy(Box::new(cause)))
}
