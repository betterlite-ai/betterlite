#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::nested::SearchContextPricing;
use betterlite_models::ptu_pricing::zeroed::{PtuZero, PtuZeroedPricing};
use betterlite_models::tiered_pricing::Scalar;
use rust_decimal::Decimal;

use super::super::error::ModelTeamAssignmentError;
use super::super::ptu::delta::{PtuPatch, ptu_pricing_delta};
use super::super::ptu::zeroed::{
    check_ptu_unpriced, is_nonzero_price, is_zero_price, ptu_zeroed_pricing, write_ptu_pricing,
};
use super::super::ptu::{
    DeploymentBlobs, check_ptu_fields_allowed, check_ptu_model_info, explicitly_cleared_ptu_fields,
    merged_ptu_model_info, ptu_scalars,
};
use super::support::{Flag, number, object, text};

fn zero() -> Json {
    Json::Number(serde_json::Number::from_f64(0.0).expect("the float parses"))
}

fn half() -> Json {
    Json::Number(serde_json::Number::from_f64(0.5).expect("the float parses"))
}

fn ptu_model_info() -> JsonObject {
    object(vec![
        ("team_id", text("team-1")),
        ("ptu_count", number(2)),
        ("cost_per_ptu_per_hour", half()),
        ("ptu_effective_from", text("2025-01-01T00:00:00Z")),
    ])
}

fn pricing_blobs<'blob>(
    model_info: &'blob JsonObject,
    litellm_params: &'blob JsonObject,
) -> DeploymentBlobs<'blob> {
    DeploymentBlobs {
        model_info,
        litellm_params,
    }
}

#[tokio::test]
async fn explicit_clears_read_null_ptu_fields() {
    let incoming = object(vec![
        ("ptu_count", Json::Null),
        ("cost_per_ptu_per_hour", half()),
        ("team_id", text("team-1")),
    ]);
    assert_eq!(
        explicitly_cleared_ptu_fields(Some(&incoming), &Flag { enabled: true }).await,
        vec!["ptu_count"]
    );
    assert!(
        explicitly_cleared_ptu_fields(Some(&incoming), &Flag { enabled: false })
            .await
            .is_empty()
    );
    assert!(
        explicitly_cleared_ptu_fields(None, &Flag { enabled: true })
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn merged_model_info_applies_clears() {
    let mut stored = ptu_model_info();
    stored.insert("unset".to_owned(), Json::Null);
    let incoming = object(vec![
        ("ptu_count", Json::Null),
        ("cost_per_ptu_per_hour", number(7)),
        ("extra", text("kept")),
    ]);
    let merged = merged_ptu_model_info(&stored, Some(&incoming), &Flag { enabled: true }).await;
    assert!(!merged.contains_key("ptu_count"));
    assert_eq!(merged.get("cost_per_ptu_per_hour"), Some(&number(7)));
    assert_eq!(merged.get("team_id"), Some(&text("team-1")));
    assert_eq!(merged.get("extra"), Some(&text("kept")));
    assert!(!merged.contains_key("unset"));
}

#[tokio::test]
async fn disabled_attribution_leaves_stored_ptu_alone() {
    let stored = ptu_model_info();
    let incoming = object(vec![("ptu_count", Json::Null)]);
    let merged = merged_ptu_model_info(&stored, Some(&incoming), &Flag { enabled: false }).await;
    assert_eq!(merged.get("ptu_count"), Some(&number(2)));
}

#[tokio::test]
async fn ptu_fields_need_attribution() {
    let supplied = object(vec![("ptu_count", number(2)), ("team_id", text("team-1"))]);
    check_ptu_fields_allowed(&supplied, &Flag { enabled: true })
        .await
        .unwrap();
    let error = check_ptu_fields_allowed(&supplied, &Flag { enabled: false })
        .await
        .expect_err("the disabled flag refuses the terms");
    assert!(matches!(
        error,
        ModelTeamAssignmentError::PtuDisabled { supplied: refused } if refused == vec!["ptu_count"]
    ));
    let cleared = object(vec![("ptu_count", Json::Null)]);
    check_ptu_fields_allowed(&cleared, &Flag { enabled: false })
        .await
        .unwrap();
}

#[test]
fn ptu_validation_reads_the_merged_terms() {
    check_ptu_model_info(&ptu_model_info()).unwrap();
    check_ptu_model_info(&object(vec![])).unwrap();
    let unpaired = object(vec![("ptu_count", number(2))]);
    let unpaired_error = check_ptu_model_info(&unpaired).expect_err("a lone count is refused");
    assert!(matches!(
        unpaired_error,
        ModelTeamAssignmentError::PtuInvalid { message }
            if message == "ptu_count and cost_per_ptu_per_hour must be set together"
    ));
    let inverted = object(vec![
        ("team_id", text("team-1")),
        ("ptu_count", number(2)),
        ("cost_per_ptu_per_hour", half()),
        ("ptu_effective_from", text("2025-01-01T00:00:00Z")),
        ("ptu_effective_to", text("2024-01-01T00:00:00Z")),
    ]);
    let inverted_error =
        check_ptu_model_info(&inverted).expect_err("an inverted window is refused");
    assert!(matches!(
        inverted_error,
        ModelTeamAssignmentError::PtuInvalid { message }
            if message == "ptu_effective_to must be after ptu_effective_from"
    ));
}

#[test]
fn scalars_read_every_shape() {
    let mut model_info = ptu_model_info();
    model_info.insert(
        "cost_per_ptu_per_hour".to_owned(),
        Json::List(vec![number(1)]),
    );
    let scalars = ptu_scalars(&model_info);
    assert_eq!(scalars.len(), 5);
    assert!(matches!(
        scalars.get("ptu_count"),
        Some(Scalar::Number(count)) if *count == serde_json::Number::from(2_i32)
    ));
    assert!(matches!(
        scalars.get("cost_per_ptu_per_hour"),
        Some(Scalar::Array(_))
    ));
    assert!(matches!(
        scalars.get("team_id"),
        Some(Scalar::Text(team)) if team == "team-1"
    ));
}

#[tokio::test]
async fn ptu_zeroing_needs_the_priced_pair() {
    let model_info = ptu_model_info();
    let empty_params = object(vec![]);
    let written = ptu_zeroed_pricing(
        pricing_blobs(&model_info, &empty_params),
        &empty_params,
        &Flag { enabled: true },
    )
    .await
    .expect("a priced PTU deployment zeroes");
    assert_eq!(
        written.entries.get("input_cost_per_token"),
        Some(&PtuZero::Rate(Decimal::ZERO))
    );
    assert_eq!(
        written.entries.get("tiered_pricing"),
        Some(&PtuZero::EmptyTiers)
    );
    assert!(matches!(
        written.entries.get("search_context_cost_per_query"),
        Some(PtuZero::SearchContext(_))
    ));

    let not_ptu = object(vec![("team_id", text("team-1"))]);
    let empty = ptu_zeroed_pricing(
        pricing_blobs(&not_ptu, &empty_params),
        &empty_params,
        &Flag { enabled: true },
    )
    .await
    .expect("a deployment without PTU has nothing to zero");
    assert!(empty.entries.is_empty());

    let disabled = ptu_zeroed_pricing(
        pricing_blobs(&model_info, &empty_params),
        &empty_params,
        &Flag { enabled: false },
    )
    .await
    .expect("a disabled flag writes no pricing");
    assert!(disabled.entries.is_empty());
}

#[tokio::test]
async fn declared_prices_zero_too() {
    let model_info = ptu_model_info();
    let params = object(vec![("cost_per_second", half())]);
    let supplied = object(vec![]);
    let written = ptu_zeroed_pricing(
        pricing_blobs(&model_info, &params),
        &supplied,
        &Flag { enabled: true },
    )
    .await
    .expect("a priced PTU deployment zeroes");
    assert_eq!(
        written.entries.get("cost_per_second"),
        Some(&PtuZero::Rate(Decimal::ZERO))
    );
}

#[tokio::test]
async fn a_supplied_price_is_refused() {
    let model_info = ptu_model_info();
    let supplied = object(vec![("input_cost_per_token", half())]);
    let error = check_ptu_unpriced(&model_info, &supplied, &Flag { enabled: true })
        .await
        .expect_err("a supplied rate is refused");
    assert_eq!(
        error.to_string(),
        "A PTU deployment bills by reserved capacity, so input_cost_per_token cannot be charged \
         on top of it. Send 0 or no value, or remove ptu_count and cost_per_ptu_per_hour to bill \
         per token."
    );
}

#[tokio::test]
async fn a_non_ptu_deployment_may_be_priced() {
    let model_info = object(vec![("team_id", text("team-1"))]);
    let supplied = object(vec![("input_cost_per_token", half())]);
    check_ptu_unpriced(&model_info, &supplied, &Flag { enabled: true })
        .await
        .unwrap();
}

#[tokio::test]
async fn null_ptu_terms_do_not_bill() {
    let model_info = object(vec![
        ("ptu_count", Json::Null),
        ("cost_per_ptu_per_hour", Json::Null),
        ("team_id", text("team-1")),
    ]);
    let supplied = object(vec![("input_cost_per_token", half())]);
    check_ptu_unpriced(&model_info, &supplied, &Flag { enabled: true })
        .await
        .unwrap();
    let written = ptu_zeroed_pricing(
        pricing_blobs(&model_info, &object(vec![])),
        &object(vec![]),
        &Flag { enabled: true },
    )
    .await
    .expect("absent PTU terms zero nothing");
    assert!(written.entries.is_empty());
}

#[tokio::test]
async fn disabled_attribution_ignores_ptu_pricing() {
    let model_info = ptu_model_info();
    let supplied = object(vec![("input_cost_per_token", half())]);
    check_ptu_unpriced(&model_info, &supplied, &Flag { enabled: false })
        .await
        .unwrap();
}

#[tokio::test]
async fn supplied_zero_and_empty_tiers_are_free() {
    let model_info = ptu_model_info();
    let supplied = object(vec![
        ("input_cost_per_token", zero()),
        ("tiered_pricing", Json::List(vec![])),
    ]);
    check_ptu_unpriced(&model_info, &supplied, &Flag { enabled: true })
        .await
        .unwrap();
    let tiers = object(vec![("tiered_pricing", Json::List(vec![number(1)]))]);
    assert!(
        check_ptu_unpriced(&model_info, &tiers, &Flag { enabled: true })
            .await
            .is_err()
    );
}

#[test]
fn price_shapes_read_as_free_or_charged() {
    zero_shapes_read_as_free();
    nonzero_shapes_read_as_charged();
}

fn zero_shapes_read_as_free() {
    let all_zero = Json::Object(object(vec![
        ("search_context_size_low", zero()),
        ("search_context_size_high", zero()),
    ]));
    assert!(!is_nonzero_price(&all_zero));
    assert!(is_zero_price(&all_zero));
    assert!(!is_zero_price(&Json::Object(object(vec![]))));
    assert!(is_zero_price(&zero()));
    assert!(is_zero_price(&Json::List(vec![])));
    assert!(!is_zero_price(&Json::Null));
    assert!(!is_zero_price(&text("0")));
    assert!(!is_nonzero_price(&zero()));
    assert!(!is_nonzero_price(&text("0.5")));
}

fn nonzero_shapes_read_as_charged() {
    let nonzero_table = Json::Object(object(vec![("search_context_size_low", half())]));
    assert!(is_nonzero_price(&nonzero_table));
    assert!(!is_zero_price(&nonzero_table));
    assert!(!is_zero_price(&half()));
    assert!(!is_zero_price(&Json::List(vec![number(1)])));
    assert!(is_nonzero_price(&half()));
    let tiny = Json::Number(serde_json::from_str("0e-30").expect("the exponent parses"));
    assert!(!is_nonzero_price(&tiny));
    let huge = Json::Number(serde_json::from_str("1e40").expect("the exponent parses"));
    assert!(is_nonzero_price(&huge));
}

#[test]
fn written_pricing_is_json() {
    let mut blob = object(vec![]);
    let pricing = PtuZeroedPricing {
        entries: [
            ("input_cost_per_token", PtuZero::Rate(Decimal::ZERO)),
            ("tiered_pricing", PtuZero::EmptyTiers),
            (
                "search_context_cost_per_query",
                PtuZero::SearchContext(SearchContextPricing {
                    search_context_size_low: Some(Decimal::ZERO),
                    search_context_size_medium: None,
                    search_context_size_high: Some(Decimal::ZERO),
                }),
            ),
        ]
        .into_iter()
        .collect(),
    };
    write_ptu_pricing(&pricing, &mut blob).expect("the zeros serialize");
    assert_eq!(blob.get("input_cost_per_token"), Some(&zero()));
    assert_eq!(blob.get("tiered_pricing"), Some(&Json::List(vec![])));
    let Some(Json::Object(search)) = blob.get("search_context_cost_per_query") else {
        panic!("the search table is an object");
    };
    assert_eq!(search.get("search_context_size_low"), Some(&zero()));
    assert_eq!(search.get("search_context_size_high"), Some(&zero()));
    assert!(!search.contains_key("search_context_size_medium"));
}

#[tokio::test]
async fn a_patch_keeps_ptu_pricing_on_a_ptu_deployment() {
    let model_info = ptu_model_info();
    let params = object(vec![]);
    let stored_info = model_info.clone();
    let patch = PtuPatch {
        litellm_params: None,
        model_info: None,
    };
    let delta = ptu_pricing_delta(
        &stored_info,
        pricing_blobs(&model_info, &params),
        patch,
        &Flag { enabled: true },
    )
    .await
    .expect("the delta computes");
    assert!(!delta.written.entries.is_empty());
    assert!(delta.released.is_empty());
}

#[tokio::test]
async fn leaving_ptu_releases_written_zeros() {
    let stored = ptu_model_info();
    let model_info = object(vec![
        ("team_id", text("team-1")),
        ("input_cost_per_token", zero()),
        ("output_cost_per_token", half()),
        ("tiered_pricing", Json::List(vec![])),
    ]);
    let params = object(vec![]);
    let patch_info = object(vec![("ptu_count", Json::Null)]);
    let patch = PtuPatch {
        litellm_params: None,
        model_info: Some(&patch_info),
    };
    let delta = ptu_pricing_delta(
        &stored,
        pricing_blobs(&model_info, &params),
        patch,
        &Flag { enabled: true },
    )
    .await
    .expect("the delta computes");
    assert!(delta.written.entries.is_empty());
    let expected: BTreeSet<&'static str> = ["input_cost_per_token", "tiered_pricing"]
        .into_iter()
        .collect();
    assert_eq!(delta.released, expected);
}

#[tokio::test]
async fn a_null_stored_count_is_not_ptu() {
    let stored = object(vec![
        ("ptu_count", Json::Null),
        ("input_cost_per_token", half()),
    ]);
    let model_info = object(vec![("input_cost_per_token", zero())]);
    let params = object(vec![]);
    let patch_info = object(vec![("ptu_count", Json::Null)]);
    let patch = PtuPatch {
        litellm_params: None,
        model_info: Some(&patch_info),
    };
    let delta = ptu_pricing_delta(
        &stored,
        pricing_blobs(&model_info, &params),
        patch,
        &Flag { enabled: true },
    )
    .await
    .expect("the delta computes");
    assert!(delta.released.is_empty());
}

#[tokio::test]
async fn a_stored_zero_without_ptu_is_not_released() {
    let stored = object(vec![("input_cost_per_token", half())]);
    let model_info = object(vec![("input_cost_per_token", zero())]);
    let params = object(vec![]);
    let patch_info = object(vec![("ptu_count", Json::Null)]);
    let patch = PtuPatch {
        litellm_params: None,
        model_info: Some(&patch_info),
    };
    let delta = ptu_pricing_delta(
        &stored,
        pricing_blobs(&model_info, &params),
        patch,
        &Flag { enabled: true },
    )
    .await
    .expect("the delta computes");
    assert!(delta.released.is_empty());
}

#[tokio::test]
async fn still_ptu_keeps_existing_zeros() {
    let stored = ptu_model_info();
    let model_info = ptu_model_info();
    let params = object(vec![("input_cost_per_token", zero())]);
    let patch_info = object(vec![("ptu_count", Json::Null)]);
    let patch = PtuPatch {
        litellm_params: None,
        model_info: Some(&patch_info),
    };
    let delta = ptu_pricing_delta(
        &stored,
        pricing_blobs(&model_info, &params),
        patch,
        &Flag { enabled: true },
    )
    .await
    .expect("the delta computes");
    assert!(!delta.written.entries.is_empty());
    assert!(delta.released.is_empty());
}

#[tokio::test]
async fn no_priced_pair_means_no_derived_numbers() {
    let stored = object(vec![("team_id", text("team-1"))]);
    let model_info = object(vec![("team_id", text("team-1"))]);
    let params = object(vec![]);
    let patch = PtuPatch {
        litellm_params: None,
        model_info: None,
    };
    let delta = ptu_pricing_delta(
        &stored,
        pricing_blobs(&model_info, &params),
        patch,
        &Flag { enabled: true },
    )
    .await
    .expect("the delta computes");
    assert!(delta.written.entries.is_empty());
    assert!(delta.released.is_empty());
}

#[test]
fn a_zero_serializes_as_a_float() {
    let mut blob = object(vec![]);
    let pricing = PtuZeroedPricing {
        entries: BTreeMap::from([("cost_per_second", PtuZero::Rate(Decimal::ZERO))]),
    };
    write_ptu_pricing(&pricing, &mut blob).expect("the zero serializes");
    assert_eq!(blob.get("cost_per_second"), Some(&zero()));
    assert_eq!(
        serde_json::to_string(blob.get("cost_per_second").expect("the zero is written"))
            .expect("the value encodes"),
        "0.0"
    );
}
