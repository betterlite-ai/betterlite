use std::fmt::Display;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use chrono::{DateTime, FixedOffset, Local, Utc};
use tokio::sync::Semaphore;

use crate::app::callbacks::alerting::jobs::SpendReportTarget;
use crate::app::inference::completion_target::Client;
use crate::app::inference::completion_target::targets::SdkBlockingTarget;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::failure_hook::ports::Clock;
use crate::health_readiness::callback_listing::CallbackEntry;
use crate::health_services::mock_requests::{MockRequest, MockRequests};
use crate::health_services::service_probes::{CallbackSource, ServiceTestError};
use crate::health_services::service_routes::{HealthServicesState, health_services_routes};
use crate::state::ServerState;

mod alerts;
mod checks;

use self::alerts::Alerts;
use super::readiness::Callbacks;

pub(super) fn router(server: &Arc<ServerState>) -> axum::Router {
    let config = &server.config;
    let shared = &server.shared;
    let callbacks: Arc<dyn CallbackSource> = Arc::new(Callbacks(Arc::clone(&shared.callbacks)));
    let state = HealthServicesState {
        mock: Arc::new(completion_ports(server)),
        checks: Arc::new(checks::Checks::new(config, shared)),
        alerts: Arc::new(Alerts {
            reports: Arc::new(SpendReportTarget {
                logging: Arc::clone(&shared.proxy_logging),
                db: shared.db.as_ref().map(Arc::clone),
            }),
            tasks: shared.http.tracker.clone(),
            report_slots: Arc::new(Semaphore::new(2)),
        }),
        callbacks,
        clock: Arc::new(LocalClock),
        settings: config.sections.health_services.clone(),
        alerting: config.sections.alert_settings.alerting.clone(),
    };
    health_services_routes(state)
}

struct CompletionPorts {
    target: SdkBlockingTarget,
    logging: OwnCallLogging,
}

fn completion_ports(server: &Arc<ServerState>) -> Result<CompletionPorts, ServiceTestError> {
    let client = Client::from_server(server).map_err(service_error)?;
    Ok(CompletionPorts {
        target: SdkBlockingTarget {
            client: Arc::new(client),
        },
        logging: OwnCallLogging::for_server(server).map_err(service_error)?,
    })
}

#[async_trait]
impl MockRequests for Result<CompletionPorts, ServiceTestError> {
    async fn send_mock_request(&self, request: &MockRequest) -> Result<(), ServiceTestError> {
        let ports = self.as_ref().map_err(Clone::clone)?;
        let mut arguments = mock_arguments(request);
        let logging = ports
            .logging
            .start_dispatch(&mut arguments)
            .map_err(service_error)?;
        {
            let mut snapshot = logging.state.lock().unwrap_or_else(PoisonError::into_inner);
            snapshot.user = Some(request.user.to_owned());
            snapshot
                .model_call_details
                .insert(String::from("user"), Json::Text(request.user.to_owned()));
        }
        let outcome = ports
            .target
            .call(arguments, Some(&logging))
            .await
            .map_err(service_error)?;
        let CallOutcome::Response(reply) = outcome else {
            return Err(ServiceTestError {
                message: String::from("the mock completion returned a stream"),
            });
        };
        ports.logging.served(
            &logging,
            SuccessResult::Chat(reply),
            Utc::now().fixed_offset(),
        );
        Ok(())
    }
}

fn mock_arguments(request: &MockRequest) -> RequestMap {
    let text = |value: &str| Json::Text(value.to_owned());
    let messages = request.messages.map(|message| {
        Json::Object(RequestMap::from([
            (String::from("role"), text(message.role)),
            (String::from("content"), text(message.content)),
        ]))
    });
    RequestMap::from([
        (String::from("model"), text(request.model)),
        (String::from("messages"), Json::List(Vec::from(messages))),
        (String::from("user"), text(request.user)),
        (String::from("mock_response"), text(request.mock_response)),
    ])
}

impl CallbackSource for Callbacks {
    fn success_callback_entries(&self) -> Vec<CallbackEntry> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .list_identities(CallbackList::Success)
            .iter()
            .cloned()
            .map(CallbackEntry::Registered)
            .collect()
    }
}

fn service_error<Source: Display>(source: Source) -> ServiceTestError {
    ServiceTestError {
        message: source.to_string(),
    }
}

struct LocalClock;

impl Clock for LocalClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Local::now().fixed_offset()
    }
}
