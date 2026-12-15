use betterlite_bedrock::{
    batch_call::transport::ControlPlaneRequest, model_routes::ParamMap,
    responses::error::ResponsesError, s3_listing::S3ListingError,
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
            Err(error) => failure(error, sent.is_empty()),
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
            Ok(
                json!({"file":file,"data":str::from_utf8(&put.body).or_value_error()?,"url":put.url}),
            )
        }
        Output::Content(content) => {
            Ok(json!({"url":content.response.request.url,"body":content.response.body}))
        }
        Output::Files(files) => {
            let url = Url::parse(&first()?.url).or_value_error()?;
            let query: BTreeMap<_, _> = url.query_pairs().collect();

            Ok(json!({"files":files,"query":query}))
        }
        Output::Deleted(file) => Ok(json!(file)),
        Output::Created(job) => {
            let request: ParamMap = serde_json::from_slice(&first()?.body)?;
            Ok(json!({"request":request,"id":job.id,"status":job.status,"input":job.input_file_id}))
        }
        Output::Batch(batch) => {
            Ok(json!({"id":batch.id,"status":batch.status,"output":batch.output_file_id}))
        }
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

fn failure(error: DispatchError, before_send: bool) -> HelperResult {
    if !before_send {
        return Err(error).or_value_error();
    }
    if let DispatchError::Native(source) = &error {
        if let NativeError::ListUnsupported { .. } = source.as_ref() {
            return Ok(json!({"supported":false}));
        }
        if let NativeError::Listing(cause) = source.as_ref() {
            if matches!(cause, S3ListingError::RetrievalUnsupported) {
                return Ok(json!({"unsupported":true}));
            }
            return Ok(json!({"error":cause.status_code()}));
        }
    }
    if matches!(&error,DispatchError::Interactive(cause) if matches!(
        cause.as_ref(),
        BedrockInteractiveError::Responses(OperationError::Leaf(ResponsesError::Fetch(_)))
    )) {
        return Ok(json!({"error":"fetch"}));
    }
    Err(error).or_value_error()
}
