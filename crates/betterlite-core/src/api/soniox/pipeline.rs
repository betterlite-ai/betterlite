pub mod audio;
pub mod error;
pub mod exchange;
pub mod hidden;
pub mod job;

mod tests;

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::pin::Pin;
use std::time::Duration;

use betterlite_openai::api::audio_file_input::{
    AuthorizedAudioFiles, ProcessedAudioFile, process_audio_file,
};
use betterlite_openai::openai_base_config::{Headers, Object};

use self::error::PipelineError;
use self::job::{
    PipelineTarget, ProcessedTarget, begin_processed, finish, logged_audio, resolve_reference,
};
use crate::api::api_boundaries::ApiLimits;
use crate::api::soniox::prepare::{PrepareInput, Prepared, prepare};
use crate::api::soniox::remote::transport::{RemoteTransport, Sleeper};
use betterlite_http::client_kind::{ClientKind, SuppliedClient};

pub struct PipelineCall<'call> {
    pub model: &'call str,
    pub optional_params: &'call Object,
    pub headers: Headers,
    pub api_key: Option<&'call str>,
    pub api_base: Option<&'call str>,
    pub environment: &'call BTreeMap<String, String>,
    pub timeout: Duration,
    pub atranscription: bool,
}

pub struct SonioxPipeline<'deps, P, S> {
    pub provider: &'deps P,
    pub sleeper: &'deps S,
    pub audio_files: &'deps (dyn AuthorizedAudioFiles + Sync),
    pub limits: ApiLimits,
    // multipart boundaries come from the caller so a test and the oracle script a fixed body
    pub boundaries: fn() -> String,
}

// The job the caller awaits: Send, so any worker can drive it after the handler runs the start
pub type JobFuture<'run> = Pin<Box<dyn Future<Output = Result<(), PipelineError>> + Send + 'run>>;

// The audio a job starts from: the caller's file, or audio the transcription seam already read.
pub trait StartTarget<'run> {
    fn into_processed(
        self,
        prepared: &Prepared,
        sources: &(dyn AuthorizedAudioFiles + Sync),
    ) -> Result<ProcessedTarget<'run>, PipelineError>;
}

impl<'run, 'file> StartTarget<'run> for PipelineTarget<'run, 'file> {
    fn into_processed(
        self,
        prepared: &Prepared,
        sources: &(dyn AuthorizedAudioFiles + Sync),
    ) -> Result<ProcessedTarget<'run>, PipelineError> {
        file_target(prepared, sources, self)
    }
}

impl<'run> StartTarget<'run> for ProcessedTarget<'run> {
    fn into_processed(
        self,
        prepared: &Prepared,
        _sources: &(dyn AuthorizedAudioFiles + Sync),
    ) -> Result<Self, PipelineError> {
        let selected = resolve_reference(
            prepared,
            self.processed,
            Ok::<ProcessedAudioFile, PipelineError>,
        )?;
        Ok(Self {
            processed: selected,
            logged_audio: self.logged_audio,
            response: self.response,
            logger: self.logger,
        })
    }
}

impl<P, S> SonioxPipeline<'_, P, S>
where
    P: RemoteTransport,
    S: Sleeper,
{
    // Both target kinds run one job; the start before the first await owns the audio file.
    #[must_use]
    pub fn transcribe<'run, T, R>(
        &'run self,
        call: &'run PipelineCall<'_>,
        target: R,
        supplied: Option<SuppliedClient<'run, T>>,
    ) -> JobFuture<'run>
    where
        T: RemoteTransport,
        R: StartTarget<'run>,
    {
        let prepared = match prepare(&PrepareInput {
            optional_params: call.optional_params,
            headers: call.headers.clone(),
            api_key: call.api_key,
            api_base: call.api_base,
            environment: call.environment,
        }) {
            Ok(prepared) => prepared,
            Err(error) => return Box::pin(ready(Err(PipelineError::from(error)))),
        };
        let expected = if call.atranscription {
            ClientKind::Asynchronous
        } else {
            ClientKind::Sync
        };
        match supplied.filter(|client| client.kind == expected) {
            Some(client) => self.launch(call, prepared, target, client.transport),
            None => self.launch(call, prepared, target, self.provider),
        }
    }

    // A supplied file is read only after the call is prepared, so a prepare error owns no audio.
    fn launch<'run, T, R>(
        &'run self,
        call: &'run PipelineCall<'_>,
        prepared: Prepared,
        target: R,
        transport: &'run T,
    ) -> JobFuture<'run>
    where
        T: RemoteTransport,
        R: StartTarget<'run>,
    {
        let resolved = target.into_processed(&prepared, self.audio_files);
        Box::pin(async move {
            let ready_target = resolved?;
            let started = begin_processed(self, call, prepared, ready_target, transport)?;
            finish(started).await
        })
    }
}

// LiteLLM reads and uploads the audio before it enters the try, so a start that fails owns no id yet
fn file_target<'run>(
    prepared: &Prepared,
    sources: &(dyn AuthorizedAudioFiles + Sync),
    target: PipelineTarget<'run, '_>,
) -> Result<ProcessedTarget<'run>, PipelineError> {
    let PipelineTarget {
        mut audio_file,
        response,
        logger,
    } = target;
    let processed = resolve_reference(prepared, audio_file.as_deref_mut(), |selected| {
        process_audio_file(audio::reborrow(selected), sources).map_err(PipelineError::from)
    })?;
    let captured = logged_audio(audio_file.as_deref());
    Ok(ProcessedTarget {
        processed,
        logged_audio: captured,
        response,
        logger,
    })
}
