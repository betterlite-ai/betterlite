use rstest::rstest;

use crate::passthrough_vertex_live::rewriter::publisher_model_suffix;

#[rstest]
#[case::bare_model(
    "gemini-live-2.5-flash",
    "publishers/google/models/gemini-live-2.5-flash"
)]
#[case::models_prefix(
    "models/gemini-live-2.5-flash",
    "publishers/google/models/gemini-live-2.5-flash"
)]
#[case::provider_prefix(
    "vertex_ai/gemini-live-2.5-flash",
    "publishers/google/models/gemini-live-2.5-flash"
)]
#[case::full_resource_keeps_publisher(
    "projects/p/locations/l/publishers/acme/models/m",
    "publishers/acme/models/m"
)]
#[case::first_publishers_segment_wins("a/publishers/x/publishers/y", "publishers/x/publishers/y")]
#[case::segment_without_prefix("publishers/acme/models/m", "publishers/acme/models/m")]
#[case::empty_model("", "publishers/google/models/")]
#[case::trailing_slash("models/", "publishers/google/models/")]
fn suffix_of(#[case] model: &str, #[case] expected: &str) {
    assert_eq!(publisher_model_suffix(model), expected);
}
