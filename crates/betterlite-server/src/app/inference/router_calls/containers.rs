use std::sync::Arc;
use std::time::Duration;

use betterlite_core::api::container_file_endpoints::call::DEFAULT_TIMEOUT_SECONDS;
use betterlite_models::tool_fees::scalar::code_interpreter_fee;
use betterlite_openai::credentials::LiteLlmGlobals;
use betterlite_sdk::router_container::client::ContainerClient;
use betterlite_sdk::router_container::sdk::ContainerSdk;
use betterlite_sdk::router_container::stack::{Configs, SessionClock, SessionCosts};
use betterlite_sdk::router_container::transport::AsyncTransport;

use crate::state::ServerState;

pub(super) fn container_sdk(state: &ServerState) -> Arc<dyn ContainerSdk> {
    let sections = &state.config.sections;
    let settings = &sections.resource_sdk_settings;
    let globals = LiteLlmGlobals {
        api_base: settings.api_base.clone(),
        api_key: settings.api_key.clone(),
        openai_key: settings.openai_key.clone(),
        organization: settings.organization.clone(),
    };
    let service = state.cost_service.service.as_ref().ok().map(Arc::clone);
    let prices = SessionCosts(move |sessions: u32, provider: &str| {
        let catalog = service.as_ref()?;
        code_interpreter_fee(
            Some(i64::from(sessions)),
            Some(provider),
            None,
            &catalog.lookup,
        )
        .ok()
    });
    let configs = Configs::new(
        sections.openai_credentials.clone(),
        globals,
        settings.openai_api_key.clone(),
        Arc::new(prices),
    );
    Arc::new(ContainerClient {
        configs,
        transport: AsyncTransport {
            client: state.shared.client.clone(),
            deadline: Duration::from_secs(DEFAULT_TIMEOUT_SECONDS),
        },
        timeout_seconds: sections.routing_timeouts.global.seconds,
        redactor: Arc::clone(&state.redactor),
        clock: SessionClock::start(),
    })
}
