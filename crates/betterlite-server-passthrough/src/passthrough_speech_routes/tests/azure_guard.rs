use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;

use super::support::{AZURE_ENV, harness, member, refusal, request, send};

const UNSUPPORTED_TAIL: &str = ". Supported prefixes are /speech/ and /speechtotext/; set AZURE_SPEECH_REGION or AZURE_SPEECH_API_BASE in the proxy environment.";
const BATCH_TAIL: &str = " manages batch transcription resources that belong to the proxy's Azure Speech subscription and whose cost is unknown at request time, so it is limited to proxy admin keys. Use /speechtotext/transcriptions:transcribe for transcription that is priced per request.";
const NO_KEY: &str =
    "Azure Speech credentials not found. Set AZURE_SPEECH_API_KEY in the proxy environment.";
const REGION_ONLY: &[(&str, &str)] = &[("AZURE_SPEECH_REGION", "westus")];

#[rstest]
#[case::unknown_prefix(AZURE_ENV, "other/v1", "/other/v1", master_caller())]
#[case::member_unknown_batch_like(AZURE_ENV, "speechtotextx/v1", "/speechtotextx/v1", member())]
#[case::no_region(&[("AZURE_SPEECH_API_KEY", "azure-key")], "speech/v1", "/speech/v1", master_caller())]
#[case::invalid_base(
    &[("AZURE_SPEECH_API_BASE", "not a URL"), ("AZURE_SPEECH_REGION", "eastus")],
    "speech/v1",
    "/speech/v1",
    master_caller()
)]
#[case::invalid_region(
    &[("AZURE_SPEECH_REGION", "bad region")],
    "speechtotext/jobs",
    "/speechtotext/jobs",
    member()
)]
#[case::empty_endpoint(AZURE_ENV, "", "/", member())]
#[tokio::test]
async fn an_unserved_path_is_refused_first(
    #[case] environment: &[(&str, &str)],
    #[case] endpoint: &str,
    #[case] path: &str,
    #[case] caller: AuthContext,
) {
    let harness = harness(environment);
    let uri = format!("/azure_speech/{endpoint}");
    let answer = send(&harness, request("POST", &uri, "", caller)).await;
    let detail = format!("Unsupported Azure Speech path: {path}{UNSUPPORTED_TAIL}");
    assert_eq!(answer.refusal(), refusal(400, &detail));
    assert!(harness.relay.calls().is_empty());
}

#[rstest]
#[case::listing(
    "GET",
    "speechtotext/v3.2/transcriptions",
    "/speechtotext/v3.2/transcriptions"
)]
#[case::through_dots(
    "DELETE",
    "speech/../speechtotext/v3.2/transcriptions/1",
    "/speechtotext/v3.2/transcriptions/1"
)]
#[case::fast_path_child(
    "POST",
    "speechtotext/transcriptions:transcribe/",
    "/speechtotext/transcriptions:transcribe/"
)]
#[tokio::test]
async fn a_batch_path_needs_an_admin(
    #[case] method: &str,
    #[case] endpoint: &str,
    #[case] path: &str,
) {
    let harness = harness(REGION_ONLY);
    let uri = format!("/azure_speech/{endpoint}");
    let answer = send(&harness, request(method, &uri, "", member())).await;
    assert_eq!(
        answer.refusal(),
        refusal(403, &format!("{method} {path}{BATCH_TAIL}"))
    );
}

#[rstest]
#[case::admin_batch(master_caller(), "speechtotext/v3.2/transcriptions")]
#[case::member_short_audio(member(), "speech/recognition/v1")]
#[case::member_fast_path(member(), "speechtotext/transcriptions:transcribe")]
#[tokio::test]
async fn a_missing_key_is_a_bad_request(#[case] caller: AuthContext, #[case] endpoint: &str) {
    let harness = harness(REGION_ONLY);
    let uri = format!("/azure_speech/{endpoint}");
    let answer = send(&harness, request("POST", &uri, "", caller)).await;
    assert_eq!(answer.refusal(), refusal(400, NO_KEY));
}

#[tokio::test]
async fn the_fast_path_is_open_to_any_key() {
    let harness = harness(AZURE_ENV);
    let uri = "/azure_speech/speechtotext/transcriptions:transcribe?api-version=2024-11-15";
    let answer = send(&harness, request("POST", uri, "", member())).await;
    assert_eq!(answer.refusal(), refusal(201, ""));
    assert_eq!(harness.relay.calls().len(), 1);
}
