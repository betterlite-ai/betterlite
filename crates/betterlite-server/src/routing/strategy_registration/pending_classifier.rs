use betterlite_router::strategy_registration::complexity::ComplexityDeclaration;
use betterlite_router::tier_definitions::checks::ClassifierKind;

// the classifier kinds whose model call has no production completion yet, and jev lacks its client and response log too
#[must_use]
pub fn pending_classifier(declared: &ComplexityDeclaration) -> Option<ClassifierKind> {
    let kind = ClassifierKind::from(declared.classifier.classifier_type);
    let calls_model = declared.classifier.classifier_llm_config.is_some();
    let pending = matches!(
        kind,
        ClassifierKind::Llm
            | ClassifierKind::LlmV2
            | ClassifierKind::Capability
            | ClassifierKind::Jev
    ) || (calls_model
        && matches!(
            kind,
            ClassifierKind::HeuristicFirst | ClassifierKind::Hybrid
        ));
    pending.then_some(kind)
}
