use serde::Deserialize;
use tokio::runtime::Builder;

use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

mod steps;

use self::steps::{file_object, pipeline};

// litellm.aingest's replacement of the provider registry with a scripted ingestion, or litellm.ingest's own file conversion
#[derive(Debug, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    Pipeline(PipelineInput),
    FileObject(FileObjectInput),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PipelineInput {
    pub(crate) provider: String,
    pub(crate) supports_existing_file_id: bool,
    pub(crate) ocr_configured: bool,
    pub(crate) file_data: Option<FileDataInput>,
    pub(crate) file_id: Option<String>,
    #[serde(default)]
    pub(crate) script: Script,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileDataInput {
    pub(crate) filename: String,
    pub(crate) content_hex: String,
    pub(crate) content_type: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FileKeys {
    pub(crate) filename: Option<String>,
    pub(crate) content: Option<String>,
    pub(crate) content_type: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct FileObjectInput {
    pub(crate) file: Option<FileKeys>,
    pub(crate) file_data: Option<FileDataInput>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Script {
    pub(crate) ocr_text: Option<String>,
    pub(crate) ocr_fail: Option<String>,
    pub(crate) chunks: Vec<String>,
    pub(crate) embeddings: Option<Vec<Vec<f64>>>,
    pub(crate) embed_fail: Option<String>,
    pub(crate) vector_store_id: Option<String>,
    pub(crate) file_id: Option<String>,
    pub(crate) store_fail: Option<String>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        match input {
            Input::Pipeline(case) => pipeline(&runtime, case),
            Input::FileObject(case) => file_object(case),
        }
    }
}
