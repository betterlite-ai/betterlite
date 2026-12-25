use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_policy::policy_suggester::{
    build_system_prompt, build_user_prompt, filter_selection,
};
use betterlite_policy::template_catalog::{TemplateRecord, local_templates};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    SystemPrompt {
        template_ids: Vec<String>,
    },
    UserPrompt {
        attack_examples: Vec<String>,
        description: String,
    },
    FilterSelection {
        result: TemplateRecord,
    },
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::SystemPrompt { template_ids } => {
                let mut records = local_templates().or_value_error()?;
                records.retain(|record| {
                    template_ids.iter().any(|id| {
                        record.get("id").and_then(TemplateRecord::as_str) == Some(id.as_str())
                    })
                });
                Ok(TemplateRecord::String(
                    build_system_prompt(&records).or_value_error()?,
                ))
            }
            Input::UserPrompt {
                attack_examples,
                description,
            } => Ok(TemplateRecord::String(build_user_prompt(
                attack_examples,
                description,
            ))),
            Input::FilterSelection { result } => {
                let records = local_templates().or_value_error()?;
                filter_selection(result.clone(), &records).or_value_error()
            }
        }
    }
}
