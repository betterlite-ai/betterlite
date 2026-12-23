use std::collections::BTreeMap;

use betterlite_config::sections::key_create::DefaultKeyGenerateParams;
use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;

use crate::key_create::tests::support::{Harness, caller_with_role, created, failure};

fn defaults() -> DefaultKeyGenerateParams {
    DefaultKeyGenerateParams::default()
}

fn every_default() -> DefaultKeyGenerateParams {
    DefaultKeyGenerateParams {
        max_budget: Some(Decimal::new(10, 0)),
        user_id: Some("default-user".to_owned()),
        team_id: Some("default-team".to_owned()),
        max_parallel_requests: Some(2),
        tpm_limit: Some(3),
        rpm_limit: Some(4),
        budget_duration: Some("1d".to_owned()),
        duration: Some("2d".to_owned()),
        models: Some(vec![JsonData::String("default-model".to_owned())]),
        metadata: Some(BTreeMap::from([(
            "default-key".to_owned(),
            JsonData::String("default-value".to_owned()),
        )])),
        object_permission: None,
    }
}

#[tokio::test]
async fn configured_defaults() {
    let harness = Harness {
        defaults: every_default(),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    let key = created(harness.create("{}").await);
    let input = harness.input();
    assert_eq!(input.created_by.as_deref(), Some("caller"));
    assert_eq!(input.key_max_budget, Some(Decimal::new(10, 0)));
    assert_eq!(input.user_id.as_deref(), Some("default-user"));
    assert_eq!(input.team_id.as_deref(), Some("default-team"));
    assert_eq!(input.max_parallel_requests, Some(2));
    assert_eq!(input.tpm_limit, Some(3));
    assert_eq!(input.rpm_limit, Some(4));
    assert_eq!(input.key_budget_duration.as_deref(), Some("1d"));
    assert_eq!(input.duration.as_deref(), Some("2d"));
    assert_eq!(input.models, vec!["default-model".to_owned()]);
    assert_eq!(
        input
            .metadata
            .0
            .as_ref()
            .and_then(|metadata| metadata.get("default-key")),
        Some(&JsonData::String("default-value".to_owned()))
    );
    assert_eq!(key.soft_budget, None);

    let mut anonymous = Harness::default();
    anonymous.caller.user_id = None;
    created(anonymous.create("{}").await);
    assert!(anonymous.input().created_by.is_none());
}

#[tokio::test]
async fn explicit_values_beat_defaults() {
    let harness = Harness {
        defaults: every_default(),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    created(
        harness
            .create(
                r#"{"max_budget": 20, "user_id": "explicit-user", "team_id": "explicit-team", "max_parallel_requests": 9, "tpm_limit": 10, "rpm_limit": 11, "budget_duration": "5d", "duration": "3d", "models": ["explicit-model"], "metadata": {"own": "value"}}"#,
            )
            .await,
    );
    let input = harness.input();
    assert_eq!(input.key_max_budget, Some(Decimal::new(20, 0)));
    assert_eq!(input.user_id.as_deref(), Some("explicit-user"));
    assert_eq!(input.team_id.as_deref(), Some("explicit-team"));
    assert_eq!(input.max_parallel_requests, Some(9));
    assert_eq!(input.tpm_limit, Some(10));
    assert_eq!(input.rpm_limit, Some(11));
    assert_eq!(input.key_budget_duration.as_deref(), Some("5d"));
    assert_eq!(input.duration.as_deref(), Some("3d"));
    assert_eq!(input.models, vec!["explicit-model".to_owned()]);
    let metadata = input.metadata.0.as_ref().expect("metadata");
    assert_eq!(
        metadata.get("own"),
        Some(&JsonData::String("value".to_owned()))
    );
    assert!(!metadata.contains_key("default-key"));
}

#[tokio::test]
async fn empty_models_default() {
    let harness = Harness {
        defaults: DefaultKeyGenerateParams {
            models: Some(vec![JsonData::String("default-model".to_owned())]),
            ..defaults()
        },
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    created(harness.create(r#"{"models": []}"#).await);
    assert_eq!(harness.input().models, vec!["default-model".to_owned()]);
}

#[tokio::test]
async fn empty_metadata_default() {
    let harness = Harness {
        defaults: DefaultKeyGenerateParams {
            metadata: Some(BTreeMap::from([(
                "default-key".to_owned(),
                JsonData::String("default-value".to_owned()),
            )])),
            ..defaults()
        },
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    created(harness.create(r#"{"metadata": {}}"#).await);
    let input = harness.input();
    let metadata = input.metadata.0.as_ref().expect("metadata");
    assert_eq!(
        metadata.get("default-key"),
        Some(&JsonData::String("default-value".to_owned()))
    );
}

#[tokio::test]
async fn explicit_null_budget_duration() {
    let harness = Harness {
        defaults: DefaultKeyGenerateParams {
            budget_duration: Some("1d".to_owned()),
            ..defaults()
        },
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    created(harness.create(r#"{"budget_duration": null}"#).await);
    created(harness.create("{}").await);
    let inputs = harness.effects.inputs.lock().expect("inputs");
    assert_eq!(inputs[0].key_budget_duration, None);
    assert_eq!(inputs[1].key_budget_duration.as_deref(), Some("1d"));
}

#[tokio::test]
async fn upperbound_after_defaults() {
    let mut harness = Harness {
        defaults: DefaultKeyGenerateParams {
            max_budget: Some(Decimal::new(5, 0)),
            ..defaults()
        },
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    harness.upperbounds.max_budget = Some(Decimal::new(2, 0));
    let rejected = failure(harness.create("{}").await);
    assert_eq!(
        rejected.failure(),
        Some((
            400,
            JsonData::Object(BTreeMap::from([(
                "error".to_owned(),
                JsonData::String(
                    "max_budget is over max limit set in config - user_value=5; max_value=2"
                        .to_owned()
                )
            )]))
        ))
    );
    assert!(harness.effects.inputs.lock().expect("inputs").is_empty());
    assert_eq!(
        harness.effects.steps(),
        vec!["end_user_budget", "output_token_estimates", "batch_limits"]
    );

    let mut filled = Harness::default();
    filled.upperbounds.max_budget = Some(Decimal::new(2, 0));
    created(filled.create("{}").await);
    created(filled.create(r#"{"max_budget": 1}"#).await);
    let inputs = filled.effects.inputs.lock().expect("inputs");
    assert_eq!(inputs[0].key_max_budget, Some(Decimal::new(2, 0)));
    assert_eq!(inputs[1].key_max_budget, Some(Decimal::new(1, 0)));
}

#[tokio::test]
async fn default_budget_not_caller_request() {
    let mut harness = Harness::default();
    let mut caller = caller_with_role(None);
    caller.is_session_token = true;
    caller.max_budget = Some(Decimal::new(100, 0));
    harness.caller = caller;
    harness.defaults = DefaultKeyGenerateParams {
        max_budget: Some(Decimal::new(500, 0)),
        ..defaults()
    };
    created(harness.create("{}").await);
    assert_eq!(harness.input().key_max_budget, Some(Decimal::new(500, 0)));
}

#[tokio::test]
async fn enterprise_params_skipped() {
    let harness = Harness::default();
    created(harness.create("{}").await);
    assert_eq!(
        harness.effects.steps(),
        vec![
            "end_user_budget",
            "output_token_estimates",
            "batch_limits",
            "custom_policy",
            "validate_resources",
            "set_object_permission",
            "unique_alias",
            "persist",
        ]
    );
}
