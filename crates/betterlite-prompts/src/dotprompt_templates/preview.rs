use std::fmt;
use std::io::Cursor;
use std::str;

use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::{PromptParams, TestPromptRequest};
use minijinja::{ErrorKind, Value};
use thiserror::Error;

use super::frontmatter::{FrontmatterError, parse_frontmatter};
use super::render::RenderError;
use super::template::{PromptTemplate, TemplateError};
use super::{bounds, conversion, sandbox};
use crate::arguments::json::Object;
use crate::dotprompt_compilation::messages::convert_to_messages;
use crate::gitlab_templates::sandbox::to_value;

const OUTPUT_BYTES: usize = 0x0010_0000;

#[derive(Error)]
pub enum PreviewError {
    #[error("the file must be UTF-8")]
    Encoding(#[from] str::Utf8Error),
    #[error("invalid prompt frontmatter")]
    Frontmatter(#[from] FrontmatterError),
    #[error("invalid template metadata")]
    Metadata(#[from] TemplateError),
    #[error("a model is required in dotprompt metadata")]
    MissingModel,
    #[error("the rendered prompt contains no messages")]
    NoMessages,
    #[error("the template exceeds the size limit")]
    TemplateSize(#[from] RenderError),
    #[error("the rendered prompt exceeds the size limit")]
    OutputSize(#[source] minijinja::Error),
    #[error("the template exhausted its rendering budget")]
    Fuel(#[source] minijinja::Error),
    #[error("could not render the prompt")]
    Render(#[source] minijinja::Error),
    #[error("could not translate prompt fields")]
    Fields(#[from] serde_json::Error),
}

// Parser sources can include excerpts from the uploaded file or inline template.
impl fmt::Debug for PreviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl From<minijinja::Error> for PreviewError {
    fn from(source: minijinja::Error) -> Self {
        if matches!(source.kind(), ErrorKind::OutOfFuel) {
            Self::Fuel(source)
        } else if matches!(source.kind(), ErrorKind::WriteFailure) {
            Self::OutputSize(source)
        } else {
            Self::Render(source)
        }
    }
}

pub fn convert(bytes: &[u8]) -> Result<Object, PreviewError> {
    // Match text-mode reads, including files with Windows line endings.
    let text = str::from_utf8(bytes)?
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let (metadata, content) = parse_frontmatter(&text)?;
    Ok(conversion::file_json(content.trim(), metadata))
}

pub fn render(request: TestPromptRequest) -> Result<PromptParams, PreviewError> {
    let (metadata, content) = parse_frontmatter(&request.dotprompt_content)?;
    let template = PromptTemplate::new(content, metadata, Some("test_prompt".to_owned()))?;
    let model = template
        .model
        .filter(|name| !name.is_empty())
        .ok_or(PreviewError::MissingModel)?;
    bounds::check_template(&template.content)?;
    let variables = request.prompt_variables.unwrap_or_default();
    let mut messages = render_messages(&template.content, &variables)?;
    if let Some(history) = request.conversation_history {
        messages.retain(|message| {
            matches!(message, Json::Object(fields)
            if matches!(fields.get("role"), Some(Json::Text(role)) if role == "system"))
        });
        messages.extend(history.into_iter().map(|message| {
            Json::Object(
                message
                    .into_iter()
                    .map(|(key, text)| (key, Json::Text(text)))
                    .collect(),
            )
        }));
    }
    let mut data = PromptParams::from([
        ("model".to_owned(), Json::Text(model)),
        ("messages".to_owned(), Json::List(messages)),
    ]);
    let mut options: PromptParams =
        serde_json::from_slice(&serde_json::to_vec(&template.optional_params)?)?;
    options.insert("stream".to_owned(), Json::Bool(true));
    data.extend(options);
    Ok(data)
}

fn render_messages(content: &str, variables: &PromptParams) -> Result<Vec<Json>, PreviewError> {
    let values: Object = serde_json::from_slice(&serde_json::to_vec(variables)?)?;
    let scope = Value::from_pairs(
        values
            .iter()
            .map(|(name, value)| (name.clone(), to_value(value))),
    );
    let env = sandbox::build();
    let template = env.template_from_str(content)?;
    let mut buffer = vec![0_u8; OUTPUT_BYTES];
    // A slice writer fails as soon as the next write exceeds the remaining capacity.
    let mut writer = Cursor::new(buffer.as_mut_slice());
    template.render_captured_to(scope, &mut writer)?;
    let written = usize::try_from(writer.position()).unwrap_or(OUTPUT_BYTES);
    buffer.truncate(written);
    let messages = convert_to_messages(str::from_utf8(&buffer)?);
    if messages.is_empty() {
        return Err(PreviewError::NoMessages);
    }
    Ok(messages)
}

mod tests;
