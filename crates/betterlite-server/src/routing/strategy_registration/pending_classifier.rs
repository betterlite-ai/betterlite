use betterlite_router::strategy_registration::complexity::ComplexityDeclaration;
use betterlite_router::tier_definitions::checks::ClassifierKind;

// the classifier kinds whose model call has no production completion yet, and jev lacks its client and response log too
#[must_use]
pub fn pending_classifier(declared: &ComplexityDeclaration) -> Option<ClassifierKind> {
    let kind = ClassifierKind::from(declared.classifier.classifier_type);
    [ClassifierKind::LlmV2, ClassifierKind::Jev]
        .contains(&kind)
        .then_some(kind)
}
