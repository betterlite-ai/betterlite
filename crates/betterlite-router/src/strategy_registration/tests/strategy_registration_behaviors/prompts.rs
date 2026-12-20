use std::sync::Arc;

use async_trait::async_trait;
use betterlite_openai::chat::{MessageContent, Role};

use crate::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::service::ClassifierRequest;
use crate::strategy_registration::complexity::classifier::Classifier;
use crate::strategy_registration::tests::{complexity, declared, register, registration};

struct CheckPrompt {
    instructions: String,
    examples: String,
}

#[async_trait]
impl ClassifierCompletion for CheckPrompt {
    async fn complete(
        &self,
        call: &ClassifierCall,
    ) -> Result<ClassifierReply, ClassifierCallError> {
        let system = call.messages.first().unwrap();
        assert_eq!(system.role, Role::System);
        let Some(MessageContent::Text(text)) = &system.content else {
            panic!("expected classifier instructions");
        };
        assert!(text.starts_with(&format!("{}\n\nTiers:\n", self.instructions)));
        assert!(text.contains(&format!("\n\nCalibration examples:\n{}\n\n", self.examples)));
        Err(ClassifierCallError::Cancelled)
    }
}

#[tokio::test]
async fn classifier_receives_trimmed_sections_at_the_character_limits() {
    let (mut deployment, facts) =
        complexity("        classifier_type: llm\n        classifier_llm_config: {model: judge}\n");
    let instructions = "\u{e9}".repeat(2000);
    let examples = "\u{4f8b}".repeat(4000);
    let fields = declared(&mut deployment);
    fields.classification_prompt = Some(format!("  {instructions}\t"));
    fields.classification_examples = Some(format!("\n{examples}  "));
    let mut registry = registration(false);
    registry.ports.classifier = Some(Arc::new(CheckPrompt {
        instructions,
        examples,
    }));
    register(&registry, &deployment, &facts).unwrap();
    let published = registry.published.load_full();
    let strategy = &published.complexity.entries["tiered"][0].strategy;
    let Classifier::Llm(service) = &strategy.classifier else {
        panic!("expected the LLM classifier");
    };
    let request = ClassifierRequest {
        prompt: "Describe this code",
        system_prompt: None,
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: None,
    };
    assert!(matches!(
        service.classify(&request).await,
        Err(ClassifierError::Cancelled)
    ));
}

#[test]
fn config_sections_do_not_yet_supply_operator_text() {
    let (mut deployment, _) = complexity(
        "        classifier_type: llm\n        classifier_llm_config: {model: judge}\n        classification_prompt: Rules\n        classification_examples: Examples\n",
    );
    let fields = declared(&mut deployment);
    assert_eq!(fields.classification_prompt, None);
    assert_eq!(fields.classification_examples, None);
}
