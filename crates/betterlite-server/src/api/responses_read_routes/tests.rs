#![cfg(test)]

mod deviation_cases;
mod failure_cases;
mod harness;
mod polling_cases;
mod provider_cases;

#[tokio::test]
async fn route_aliases() {
    provider_cases::route_aliases().await;
}

#[tokio::test]
async fn provider_body_precedence() {
    provider_cases::provider_body_precedence().await;
}

#[tokio::test]
async fn pre_call_model_alias_preserves_client_model() {
    provider_cases::pre_call_model_alias_preserves_client_model().await;
}

#[tokio::test]
async fn input_items_query_and_body() {
    provider_cases::input_items_query_and_body().await;
}

#[tokio::test]
async fn polling_get() {
    polling_cases::polling_http_cases(polling_cases::PollingSuite::Get).await;
}

#[tokio::test]
async fn polling_mutations() {
    polling_cases::polling_http_cases(polling_cases::PollingSuite::Mutations).await;
}

#[tokio::test]
async fn polling_owner_denial() {
    polling_cases::polling_owner_denial().await;
}

#[tokio::test]
async fn authentication() {
    polling_cases::authentication().await;
}

#[tokio::test]
async fn provider_flow_headers_and_errors() {
    provider_cases::provider_flow_headers_and_errors().await;
}

#[tokio::test]
async fn provider_options_reach_all_operations() {
    provider_cases::provider_options_reach_all_operations().await;
}

#[tokio::test]
async fn compatibility_deviations() {
    Box::pin(deviation_cases::compatibility_deviations()).await;
}

#[tokio::test]
async fn failure_and_echo_cases() {
    failure_cases::failure_and_echo_cases().await;
}
