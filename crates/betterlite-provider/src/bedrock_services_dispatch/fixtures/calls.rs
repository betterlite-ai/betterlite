use super::super::{
    PrepareError,
    native::{FileAction, Native},
};
use super::settings::Settings;
use super::{Action, DispatchError, Fixture, Images, Operation, Output, Probe, dispatch, images};
use betterlite_bedrock::{
    credentials::CredentialSource, s3_listing::requests::S3FilesRequest,
    signing::target::RegionInputs,
};
use betterlite_models::resolution::ResolutionContext;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use std::num::NonZeroUsize;

pub(super) async fn run<Resolver>(
    fixture: &Fixture,
    action: &Action,
    source: &Resolver,
    identity: &str,
    resolution: &ResolutionContext<'_>,
) -> Result<Output, DispatchError>
where
    Resolver: CredentialSource,
{
    if matches!(action, Action::Images { .. }) {
        return run_images_action(fixture, action, resolution).await;
    }
    run_native(fixture, action, source, identity, resolution).await
}

async fn run_native<Resolver>(
    fixture: &Fixture,
    action: &Action,
    source: &Resolver,
    identity: &str,
    resolution: &ResolutionContext<'_>,
) -> Result<Output, DispatchError>
where
    Resolver: CredentialSource,
{
    let mut settings = Settings::new(identity)?;
    let headers = fixture.headers();
    let request = S3FilesRequest {
        optional_params: &settings.optional,
        litellm_params: &mut settings.fields,
        access: &settings.access,
        environment: resolution.environment,
        region_inputs: RegionInputs::default(),
        now: settings.now,
    };
    let file;
    let call = match action {
        Action::Content(id) => Native::Files(request, FileAction::Content(id), &headers),
        Action::Delete(id) => Native::Files(request, FileAction::Delete(id), &headers),
        Action::List => {
            let listing = FileAction::List {
                purpose: Some("batch"),
                max_pages: NonZeroUsize::new(fixture.reply_count()).unwrap_or(NonZeroUsize::MIN),
            };
            Native::Files(request, listing, &headers)
        }
        Action::Metadata => Native::Metadata,
        Action::Upload(data) => {
            file = FileData::Tuple3 {
                filename: Some("input.jsonl".to_owned()),
                content: FileBody::Bytes(data.as_bytes().to_vec()),
                content_type: Some("application/jsonl".to_owned()),
            };
            settings.upload(Settings::prepared(resolution)?, &file, resolution)
        }
        Action::Create(id) => {
            settings.create(Settings::prepared(resolution)?, id, resolution.environment)
        }
        Action::Job(job) => settings.job(job),
        Action::ListBatches => Native::ListBatches,
        Action::Images { .. } => return run_images_action(fixture, action, resolution).await,
    };
    let operation = Operation::<Probe, Probe>::Native(Box::new(call));
    dispatch(operation, source, fixture, Images::default()).await
}

async fn run_images_action(
    fixture: &Fixture,
    action: &Action,
    resolution: &ResolutionContext<'_>,
) -> Result<Output, DispatchError> {
    let Action::Images {
        url,
        data,
        batch,
        api_base,
        api_key,
        leaf_api_base,
        leaf_api_key,
    } = action
    else {
        return Err(DispatchError::Prepare(Box::new(PrepareError::Provider)));
    };
    let call = images::Call {
        url,
        data: data.as_deref(),
        batch: *batch,
        api_base: api_base.as_deref(),
        api_key: api_key.as_ref(),
        leaf_api_base: leaf_api_base.as_deref(),
        leaf_api_key: leaf_api_key.as_ref(),
    };
    images::run(fixture, call, resolution).await
}
