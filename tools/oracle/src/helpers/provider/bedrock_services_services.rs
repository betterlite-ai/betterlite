use betterlite_bedrock::{
    batch_call::{error::BatchCallError, transport::ControlPlaneRequest},
    file_content::FileContentError,
    model_routes::ParamMap,
    responses::error::ResponsesError,
    s3_listing::S3ListingError,
};

use betterlite_oracle_helper_api::{
    error::OrHelperError as _,
    helper::{Helper, HelperResult},
};
use betterlite_provider::{
    bedrock_interactive_dispatch::{
        BedrockInteractiveResult, error::BedrockInteractiveError, responses::OperationError,
    },
    bedrock_services_dispatch::{
        BedrockServicesResult as Output, DispatchError,
        fixtures::{Action, Fixture, Reply},
        native::NativeError,
    },
};
use serde::Deserialize;
use serde_json::json;
use std::{collections::BTreeMap, io::Error, str};
use tokio::runtime::Builder;
use url::Url;

mod tests;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    action: Action,
    replies: Vec<Reply>,
}

impl Helper for Op {
    type Input = Input;
    fn run(input: &Self::Input) -> HelperResult {
        let fixture = Fixture::new(&input.replies);
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let result = runtime.block_on(fixture.execute(&input.action));
        let sent = fixture.sent();
        match result {
            Ok(output) => project(output, &sent),
            Err(error) => failure(error),
        }
    }
}

fn project(output: Output, sent: &[ControlPlaneRequest]) -> HelperResult {
    let first = || {
        sent.first()
            .ok_or_else(|| Error::other("missing Bedrock request"))
    };
    match output {
        Output::Uploaded(file) => {
            let put = first()?;
            let data = str::from_utf8(&put.body).or_value_error()?;
            Ok(json!({"file":file,"data":data,"url":put.url}))
        }
        Output::Content(content) => {
            Ok(json!({"url":content.response.request.url,"body":content.response.body}))
        }
        Output::Files(entries) => {
            let rows = queries(sent)?;
            Ok(json!({"files":entries,"queries":rows}))
        }
        Output::Deleted(file) => Ok(json!(file)),
        Output::Created(job) => {
            let request: ParamMap = serde_json::from_slice(&first()?.body)?;
            Ok(json!({"request":request,"id":job.id,"status":job.status,"input":job.input_file_id}))
        }
        Output::Batch(batch) => Ok(json!({
            "id":batch.id, "status":batch.status, "output":batch.output_file_id,
            "errors":batch.errors,
        })),
        Output::Interactive(value) => {
            let BedrockInteractiveResult::Responses(reply) = *value else {
                return Err(Error::other("expected Responses")).or_value_error();
            };
            let body: ParamMap = serde_json::from_slice(&reply.request.body)?;
            Ok(json!(body))
        }
        Output::Agent(_) => Err(Error::other("unexpected agent call")).or_value_error(),
    }
}

fn queries(sent: &[ControlPlaneRequest]) -> HelperResult {
    if sent.is_empty() {
        return Err(Error::other("missing Bedrock request")).or_value_error();
    }
    let mut rows = Vec::with_capacity(sent.len());
    for request in sent {
        let url = Url::parse(&request.url).or_value_error()?;
        let query: BTreeMap<String, String> = url
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        rows.push(query);
    }
    Ok(json!(rows))
}

fn failure(error: DispatchError) -> HelperResult {
    if let DispatchError::Native(native) = &error {
        let row = match native.as_ref() {
            NativeError::ListUnsupported { .. } => return Ok(json!({"supported":false})),
            NativeError::Listing(S3ListingError::RetrievalUnsupported) => {
                return Ok(json!({"unsupported":true}));
            }
            NativeError::Listing(cause) => Some((cause.status_code(), None)),
            NativeError::Content(FileContentError::Bedrock { status, .. }) => {
                Some((Some(*status), None))
            }
            NativeError::Job(BatchCallError::Client { status, code, .. }) => {
                Some((Some(*status), code.clone()))
            }
            NativeError::Content(FileContentError::Header(_))
            | NativeError::Job(_)
            | NativeError::Retrieve(_)
            | NativeError::PageLimit => Some((None, None)),
            NativeError::Upload(_)
            | NativeError::Header
            | NativeError::EndpointOverride
            | NativeError::Parameters(_)
            | NativeError::Create(_)
            | NativeError::Transport(_)
            | NativeError::Rejected(_) => None,
        };
        if let Some((status, code)) = row {
            return Ok(json!({
                "error": {"status": status, "type": null, "param": null, "code": code}
            }));
        }
    }
    if matches!(
        &error,
        DispatchError::Interactive(cause)
            if matches!(
                cause.as_ref(),
                BedrockInteractiveError::Responses(OperationError::Leaf(ResponsesError::Fetch(_)))
            )
    ) {
        return Ok(json!({"error":"fetch"}));
    }
    Err(error).or_value_error()
}
