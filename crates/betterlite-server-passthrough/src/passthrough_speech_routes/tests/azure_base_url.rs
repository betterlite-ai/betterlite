use rstest::rstest;
use url::Url;

use crate::passthrough_speech_routes::azure::resolve_azure_speech_base_url;

const CUSTOM: &str = "https://speech.custom.example/base";

#[rstest]
#[case::short_audio(
    "/speech/v1",
    None,
    Some("westus"),
    Some("https://westus.stt.speech.microsoft.com/")
)]
#[case::batch(
    "/speechtotext/v3.2/x",
    None,
    Some("westus"),
    Some("https://westus.api.cognitive.microsoft.com/")
)]
#[case::api_base_wins("/speech/v1", Some(CUSTOM), Some("westus"), Some(CUSTOM))]
#[case::api_base_serves_batch("/speechtotext/v3.2/x", Some(CUSTOM), None, Some(CUSTOM))]
#[case::empty_api_base(
    "/speech/v1",
    Some(""),
    Some("eastus"),
    Some("https://eastus.stt.speech.microsoft.com/")
)]
#[case::unknown_prefix("/other/v1", Some(CUSTOM), Some("westus"), None)]
#[case::prefix_without_slash("/speech", None, Some("westus"), None)]
#[case::nothing_set("/speech/v1", None, None, None)]
#[case::empty_region("/speechtotext/v3.2/x", None, Some(""), None)]
fn the_base_follows_the_family(
    #[case] path: &str,
    #[case] api_base: Option<&str>,
    #[case] region: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let base = resolve_azure_speech_base_url(path, api_base, region);
    assert_eq!(base.as_ref().map(Url::as_str), expected);
}
