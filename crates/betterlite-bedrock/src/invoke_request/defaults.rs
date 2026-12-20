use crate::legacy_models::constructors::{ConstructorError, apply};
use crate::legacy_models::family::{ClassAttributes, Family, LegacyConfig};
use betterlite_config::sections::bedrock_invoke_request::values::CohereValues;

#[derive(Clone, Debug, Default)]
pub struct CohereDefaults {
    pub attributes: ClassAttributes,
}

impl CohereDefaults {
    pub fn update(&mut self, values: &CohereValues) -> Result<(), ConstructorError> {
        apply(&mut self.attributes, values)?;
        Ok(())
    }

    #[must_use]
    pub fn get_config(&self) -> ClassAttributes {
        // Claude2 and command-r share the filter that retains single-underscore attributes.
        LegacyConfig {
            family: Family::Anthropic,
            attributes: self.attributes.clone(),
        }
        .get_config()
    }
}
