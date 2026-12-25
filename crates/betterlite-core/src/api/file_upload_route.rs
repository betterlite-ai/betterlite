use betterlite_error::proxy_exception::ProxyException;
use betterlite_openai::files::records::{CreatePurpose, FilesPurpose};
use indexmap::IndexMap;
use serde::Deserialize as _;
use serde::de::value::{Error as ValueError, StrDeserializer};

use crate::api::file_storage_service::service::invalid_request;

mod tests;

const PURPOSES: &str = "('assistants', 'assistants_output', 'batch', 'batch_output', 'fine-tune', 'fine-tune-results', 'vision', 'user_data', 'evals', 'messages')";

#[derive(Debug, Clone, Copy)]
pub struct Purpose<'form> {
    pub(crate) kind: FilesPurpose,
    pub(crate) name: &'form str,
}

impl<'form> TryFrom<&'form str> for Purpose<'form> {
    type Error = Box<ProxyException>;

    fn try_from(name: &'form str) -> Result<Self, Self::Error> {
        let kind = FilesPurpose::deserialize(StrDeserializer::<ValueError>::new(name)).map_err(
            |_source| {
                let message = format!("Invalid purpose: {name}. Must be one of: {PURPOSES}");
                Box::new(invalid_request(message, "purpose"))
            },
        )?;
        Ok(Self { kind, name })
    }
}

impl<'form> Purpose<'form> {
    // The SDK exposes only four purposes but its multipart encoder merges extra_body last.
    #[must_use]
    pub fn sdk_fields(self) -> (CreatePurpose, Option<IndexMap<String, String>>) {
        match self.kind {
            FilesPurpose::Assistants => (CreatePurpose::Assistants, None),
            FilesPurpose::Batch => (CreatePurpose::Batch, None),
            FilesPurpose::FineTune => (CreatePurpose::FineTune, None),
            FilesPurpose::Messages => (CreatePurpose::Messages, None),
            FilesPurpose::AssistantsOutput
            | FilesPurpose::BatchOutput
            | FilesPurpose::FineTuneResults
            | FilesPurpose::Vision
            | FilesPurpose::UserData
            | FilesPurpose::Evals => {
                let fields = IndexMap::from([("purpose".to_owned(), self.name.to_owned())]);
                (CreatePurpose::Assistants, Some(fields))
            }
        }
    }

    pub(crate) fn from_upload(
        purpose: CreatePurpose,
        fields: Option<&'form IndexMap<String, String>>,
    ) -> Result<Self, Box<ProxyException>> {
        let name = fields.and_then(|body| body.get("purpose"));
        Self::try_from(name.map_or_else(|| purpose.wire_name(), String::as_str))
    }
}
