use betterlite_context::media_optional_params::error::MediaParamsError;
use betterlite_openai::api::audio_file_input::AudioFile;
use rstest::rstest;

use super::support::request_for;
use super::{Harness, TargetKind, params, response, runtime, secret, value, wav};
use crate::api::resource_sdk_settings::live_chains::fixtures::environment_only;
use crate::api::transcription_call::error::TranscriptionError;

const SRT_REFUSAL: &str = "Groq doesn't support response_format=srt. To drop unsupported openai params from the call, set `litellm.drop_params = True`";

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Sent(Option<&'static str>),
    Refused,
}

// get_optional_params_transcription's groq branch: GroqSTTConfig's params, then its response format check
#[rstest]
#[case::verbose_json_kept("verbose_json", "{}", Outcome::Sent(Some(r#""verbose_json""#)))]
#[case::srt_refused("srt", "{}", Outcome::Refused)]
#[case::srt_dropped_with_drop_params("srt", r#"{"drop_params":true}"#, Outcome::Sent(None))]
fn groq_transcription_params(#[case] format: &str, #[case] kwargs: &str, #[case] outcome: Outcome) {
    runtime().block_on(async {
        let harness = Harness::new();
        harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
        let mut request = request_for("groq/whisper-large-v3");
        request.language = Some(String::from("en"));
        request.response_format = Some(format.to_owned());
        request.params = params(kwargs);
        let audio = wav(1);
        let answer = harness
            .service()
            .transcription(&request, AudioFile::Bytes(&audio))
            .await;
        match outcome {
            Outcome::Sent(sent) => {
                answer.expect("the groq transcription succeeds");
                let target = harness.dispatch.last();
                assert_eq!(target.kind, TargetKind::OpenAi);
                assert_eq!(target.model, "whisper-large-v3");
                assert_eq!(
                    target.optional_params.get("language"),
                    Some(&value(r#""en""#))
                );
                assert_eq!(
                    target.optional_params.get("response_format"),
                    sent.map(value).as_ref()
                );
            }
            Outcome::Refused => {
                let Err(TranscriptionError::Params(MediaParamsError::Mapper(error))) = answer
                else {
                    panic!("the groq mapper refuses srt");
                };
                assert_eq!(error.status_code, 400);
                assert_eq!(error.message, SRT_REFUSAL);
                assert!(harness.dispatch.targets().is_empty());
            }
        }
    });
}

// transcription()'s OpenAI branch: only openai keeps litellm.openai_key, OPENAI_API_KEY and OPENAI_ORGANIZATION
#[rstest]
#[case::groq_takes_litellm_api_key(
    "groq/whisper-large-v3",
    Some("litellm-key"),
    Some("litellm-key"),
    None,
    "https://api.groq.com/openai/v1"
)]
#[case::groq_without_litellm_api_key(
    "groq/whisper-large-v3",
    None,
    None,
    None,
    "https://api.groq.com/openai/v1"
)]
#[case::openai_keeps_its_chain(
    "openai/whisper-1",
    None,
    Some("litellm-openai-key"),
    Some("env-org"),
    "https://api.openai.com/v1"
)]
fn no_openai_key_reaches_groq(
    #[case] model: &str,
    #[case] litellm_key: Option<&str>,
    #[case] sent_key: Option<&str>,
    #[case] sent_organization: Option<&str>,
    #[case] sent_base: &str,
) {
    runtime().block_on(async {
        let mut harness = Harness::new();
        harness.settings.api_key = litellm_key.map(secret);
        harness.settings.openai_key = Some(secret("litellm-openai-key"));
        harness.secrets = environment_only(&[
            ("OPENAI_API_KEY", "env-openai-key"),
            ("OPENAI_ORGANIZATION", "env-org"),
        ]);
        harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
        let audio = wav(1);
        harness
            .service()
            .transcription(&request_for(model), AudioFile::Bytes(&audio))
            .await
            .expect("the transcription succeeds");
        let target = harness.dispatch.last();
        assert_eq!(target.kind, TargetKind::OpenAi);
        assert_eq!(target.api_key.as_deref(), sent_key);
        assert_eq!(target.organization.as_deref(), sent_organization);
        assert_eq!(target.api_base.as_deref(), Some(sent_base));
    });
}
