#![cfg(test)]

use std::sync::Arc;

use crate::api::resource_sdk_settings::live_chains::LiveChainError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;

use super::{
    FineTuningCancel, FineTuningCancelError, OptionalTimeout, Recorded, ScriptFailure, base_params,
    base_settings, call, recorded_calls, scripted,
};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, reads, recording};

#[tokio::test]
async fn live_azure_cancel() {
    let (dispatch, calls) = scripted();
    let reader = recording(&[("AZURE_API_KEY", "managed")]);
    let service = FineTuningCancel {
        dispatch,
        settings: base_settings(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let request = call(Some("azure"), base_params());
    service.run(&request).await.unwrap();
    assert_eq!(
        reads(&reader),
        [
            "AZURE_API_BASE",
            "AZURE_API_VERSION",
            "AZURE_OPENAI_API_KEY",
            "AZURE_API_KEY"
        ]
    );
    answer(&reader, "AZURE_API_KEY", "rotated");
    service.run(&request).await.unwrap();
    let recorded = recorded_calls(&calls);
    let [
        Recorded::Azure { api_key: first, .. },
        Recorded::Azure {
            api_key: second, ..
        },
    ] = recorded.as_slice()
    else {
        panic!("expected two Azure cancellations");
    };
    assert_eq!(first.as_deref(), Some("managed"));
    assert_eq!(second.as_deref(), Some("rotated"));
}

#[tokio::test]
async fn live_cancel_unset_order() {
    let (dispatch, calls) = scripted();
    let reader = recording(&[]);
    let service = FineTuningCancel {
        dispatch,
        settings: base_settings(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    service
        .run(&call(Some("azure"), base_params()))
        .await
        .unwrap();
    assert!(matches!(
        recorded_calls(&calls).as_slice(),
        [Recorded::Azure { api_key: None, .. }]
    ));
    assert_eq!(
        reads(&reader),
        [
            "AZURE_API_BASE",
            "AZURE_API_VERSION",
            "AZURE_OPENAI_API_KEY",
            "AZURE_API_KEY"
        ]
    );
}

#[tokio::test]
async fn live_cancel_skips_lookups() {
    let (dispatch, calls) = scripted();
    let reader = recording(&[]);
    let service = FineTuningCancel {
        dispatch,
        settings: base_settings(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let mut params = base_params();
    params.timeout = Some(OptionalTimeout::Text("bad".to_owned()));
    let error = service.run(&call(Some("azure"), params)).await.unwrap_err();
    assert!(matches!(error, FineTuningCancelError::Timeout(_)));
    let unsupported = call(Some("vertex_ai"), base_params());
    let other = service.run(&unsupported).await.unwrap_err();
    assert!(matches!(other, FineTuningCancelError::Unsupported { .. }));
    assert!(recorded_calls(&calls).is_empty());
    service
        .run(&call(Some("openai"), base_params()))
        .await
        .unwrap();
    assert!(reads(&reader).is_empty());
}

#[test]
fn live_cancel_lookup_error() {
    let error = FineTuningCancelError::<ScriptFailure>::from(LiveChainError::Lookup {
        name: "AZURE_API_KEY",
        source: SecretLookupError::EnvironmentVariableMissing {
            name: "internal".to_owned(),
        },
    });
    assert!(matches!(error, FineTuningCancelError::Secret(_)));
    assert!(error.error_fields().is_none());
    assert!(error.to_string().contains("AZURE_API_KEY"));
}
