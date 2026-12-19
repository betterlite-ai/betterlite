use std::time::Duration;

use betterlite_config::sections::batch_route_support::Settings;

use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;

use super::super::error::BatchRouteSupportError;
use super::super::input::BatchRouteSupportInput;
use super::super::result::{BatchRouteSupportResult, RouteDiagnostic};
use super::{Deps, FakeFiles, create_call};

#[test]
fn a_failed_lookup_warning_survives_a_provider_failure() {
    let mut deps = Deps::new(Settings::default(), Some(FakeFiles::failing()));
    deps.provider.refusal = Some("the router refused the batch create");
    let input = BatchRouteSupportInput::CreateProviderBatch {
        call: Box::new(create_call()),
    };
    match deps.run(&input) {
        Err(BatchRouteSupportError::Provider {
            diagnostics,
            source,
        }) => {
            assert_eq!(source.to_string(), "the router refused the batch create");
            assert_eq!(
                diagnostics,
                vec![RouteDiagnostic {
                    level: DiagnosticLevel::Warning,
                    message: "create_batch: managed file lookup failed for litellm_file_lookup: the managed-file row lookup failed".to_owned(),
                }]
            );
        }
        mutated => panic!("expected the provider failure, got {mutated:?}"),
    }
}

#[test]
fn a_stranded_lookup_falls_back_with_a_warning() {
    let mut deps = Deps::new(Settings::default(), Some(FakeFiles::stranded()));
    deps.deadline = Duration::from_millis(1);
    let input = BatchRouteSupportInput::ResolveInputFileStorageUrl {
        input_file_id: "litellm_file_lookup".to_owned(),
    };
    match deps.run(&input) {
        Ok(BatchRouteSupportResult::ResolvedInputFileStorageUrl(answer)) => {
            assert_eq!(answer.url, None);
            assert_eq!(answer.diagnostics.len(), 1);
            let diagnostic = answer
                .diagnostics
                .first()
                .expect("the timeout warning is present");
            assert_eq!(diagnostic.level, DiagnosticLevel::Warning);
            assert!(
                diagnostic.message.contains("did not finish within"),
                "{}",
                diagnostic.message
            );
        }
        mutated => panic!("expected the fallback answer, got {mutated:?}"),
    }
}

#[test]
fn a_stranded_provider_create_is_cut_off() {
    let mut deps = Deps::new(Settings::default(), None);
    deps.provider.stranded = true;
    deps.deadline = Duration::from_millis(1);
    let input = BatchRouteSupportInput::CreateProviderBatch {
        call: Box::new(create_call()),
    };
    match deps.run(&input) {
        Err(BatchRouteSupportError::ProviderDeadline {
            deadline,
            diagnostics,
        }) => {
            assert_eq!(deadline, Duration::from_millis(1));
            assert!(diagnostics.is_empty());
        }
        mutated => panic!("expected the provider deadline, got {mutated:?}"),
    }
}
