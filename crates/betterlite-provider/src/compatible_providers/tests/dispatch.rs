#![cfg(test)]

use super::super::CompatibleRequest;
use super::super::dispatch::{Context, Event, Handler, Logger, dispatch};
use crate::operation::{ChatOperation, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use rstest::rstest;
use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

struct Port {
    order: Arc<Mutex<Vec<String>>>,
    expected: (Option<u8>, Option<u8>, Option<u8>),
    failure: bool,
}
impl Handler<u8, u8, u8> for Port {
    type Output = ();
    type Error = String;
    type Pending = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
    fn begin(
        &mut self,
        context: Context<u8, u8, u8>,
        prepared: PreparedRequest,
    ) -> Result<Self::Pending, Self::Error> {
        let ports = (
            context.client,
            context.provider_config,
            context.shared_session,
        );
        if ports != self.expected {
            return Err(String::from("the forwarded ports must be preserved"));
        }
        if !matches!(prepared, PreparedRequest::Compatible(_)) {
            return Err(String::from("the prepared request must be compatible"));
        }
        let Ok(mut begun) = self.order.lock() else {
            return Err(String::from("the order lock was poisoned"));
        };
        begun.push(String::from("begin"));
        if self.failure {
            return Err(String::from("original failure"));
        }
        let order = Arc::clone(&self.order);
        Ok(Box::pin(async move {
            order.lock().unwrap().push(String::from("await"));
            Ok(())
        }))
    }
}
impl Logger for Port {
    fn post_call(&mut self, event: Event<'_>) {
        let text = match event {
            Event::Returned {
                async_handle,
                headers,
            } => {
                assert!(async_handle);
                assert_eq!(headers.get("supplied"), Some(&String::from("header")));
                String::from("returned")
            }
            Event::Failure {
                original_error,
                headers,
            } => {
                assert_eq!(headers.get("supplied"), Some(&String::from("header")));
                original_error.to_string()
            }
        };
        self.order.lock().unwrap().push(text);
    }
}

#[rstest]
#[case::deepseek(ProviderId::Deepseek, (Some(1), Some(2), Some(3)), true, vec!["begin", "original failure"])]
#[case::heroku(ProviderId::Heroku, (Some(1), Some(2), Some(3)), true, vec!["begin", "original failure"])]
#[case::cometapi(ProviderId::Cometapi, (Some(1), Some(2), Some(3)), false, vec!["begin", "returned", "await"])]
#[case::compactifai(ProviderId::Compactifai, (Some(1), Some(2), None), false, vec!["begin", "await"])]
#[case::datarobot(ProviderId::Datarobot, (Some(1), Some(2), None), false, vec!["begin", "await"])]
#[case::gradient(ProviderId::GradientAi, (None, None, Some(3)), false, vec!["begin", "await"])]
#[case::gdc(ProviderId::Gdc, (Some(1), Some(2), None), false, vec!["begin", "await"])]
#[case::bytez(ProviderId::Bytez, (Some(1), Some(2), None), false, vec!["begin", "await"])]
#[tokio::test]
async fn dispatch_preserves_ports_and_hook_order(
    #[case] provider: ProviderId,
    #[case] expected: (Option<u8>, Option<u8>, Option<u8>),
    #[case] failure: bool,
    #[case] events: Vec<&str>,
) {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut handler = Port {
        order: Arc::clone(&order),
        expected,
        failure,
    };
    let mut logger = Port {
        order: Arc::clone(&order),
        expected,
        failure,
    };
    let context = context(provider);
    let result = dispatch(
        OperationRequest::Compatible(CompatibleRequest { provider }),
        context,
        &mut handler,
        &mut logger,
    )
    .await;
    if failure {
        assert!(result.is_err());
    } else {
        result.unwrap();
    }
    assert_eq!(*order.lock().unwrap(), events);
}

fn context(provider: ProviderId) -> Context<u8, u8, u8> {
    let mut deployment = Deployment::from_params(
        serde_json::from_str(
            r#"{"model":"fixture","api_base":"https://mock.test/v1/projects/project/locations/location/chat/completions","api_key":"fixture-key"}"#,
        )
        .unwrap(),
    )
    .unwrap();
    if provider == ProviderId::Bytez {
        deployment.model = String::from("org/model");
    }
    let request =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"hello"}]}"#).unwrap();
    Context {
        operation: OperationRequest::Chat(Box::new(ChatOperation {
            model: String::from("fixture"),
            request,
            control: ControlOptions::default(),
        })),
        deployment,
        catalog: CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
        client: Some(1),
        provider_config: Some(2),
        shared_session: Some(3),
        headers: Headers::from([(String::from("supplied"), String::from("header"))]),
        acompletion: true,
    }
}
