#![cfg(test)]

mod cases;
mod http_dispatch;
mod resolution;
mod safety;
pub(super) mod support;

use rstest::rstest;

#[derive(Clone, Copy)]
enum Family {
    Chat,
    Embedding,
    Text,
    OpenAiRegression,
    MissingBase,
    ConfigRanks,
    OSeries,
    Http,
    HeaderRetryMerge,
}

// One row per azure provider oracle case file, each driving the production composition.
#[rstest]
#[case::azure_chat_dispatch(Family::Chat)]
#[case::azure_embedding_dispatch(Family::Embedding)]
#[case::azure_text_dispatch(Family::Text)]
#[case::azure_openai_regression(Family::OpenAiRegression)]
#[case::azure_missing_base(Family::MissingBase)]
#[case::azure_config_ranks(Family::ConfigRanks)]
#[case::azure_o_series_dispatch(Family::OSeries)]
#[case::azure_provider_dispatch_http(Family::Http)]
#[case::azure_header_retry_merge(Family::HeaderRetryMerge)]
#[tokio::test]
async fn azure_dispatch_cases(#[case] family: Family) {
    match family {
        Family::Chat => cases::chat_dispatch(),
        Family::Embedding => cases::embedding_dispatch(),
        Family::Text => cases::text_dispatch(),
        Family::OpenAiRegression => cases::openai_regression(),
        Family::MissingBase => resolution::missing_base(),
        Family::ConfigRanks => resolution::config_ranks(),
        Family::OSeries => cases::o_series_dispatch(),
        Family::Http => http_dispatch::check_all().await,
        Family::HeaderRetryMerge => resolution::header_retry_merge(),
    }
}

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use crate::prepared::PreparedRequest;
    let model = "gpt-http-upstream";
    let request = fixture::chat(model);
    let target = http_dispatch::deployment("https://deployment.test");
    let PreparedRequest::Chat(sent) = fixture::prepare("azure", target, &request).await else {
        panic!("expected chat")
    };
    fixture::wire(&sent.http.headers, &sent.http.body);
}
