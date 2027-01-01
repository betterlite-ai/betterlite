use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use rstest::rstest;
use serde_json::Number;

use super::support::{BootEnv, config_with_lookup, environment, run_without_cache};

const ATTRIBUTION_ON: (&str, &str) = (PTU_COST_ATTRIBUTION_ENV_VAR, "true");

fn openai_params(extra: &[(&str, &str)]) -> JsonObject {
    let mut params = JsonObject::from_iter([
        ("model".to_owned(), Json::Text("openai/gpt-4o".to_owned())),
        ("api_key".to_owned(), Json::Text("oracle-key".to_owned())),
    ]);
    for (key, value) in extra {
        params.insert((*key).to_owned(), Json::Text((*value).to_owned()));
    }
    params
}

// known-model has no model_info, and reserved-model is a complete reservation whose id line the test chooses.
fn two_models(id_line: &str) -> String {
    format!(
        "model_list:\n  - model_name: known-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: oracle-key\n  - model_name: reserved-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: oracle-key\n    model_info:\n{id_line}      team_id: team-a\n      ptu_count: 2\n      cost_per_ptu_per_hour: 3.5\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n"
    )
}

async fn installed(source: &str, pairs: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
    let env = BootEnv::new(environment(pairs));
    let mut config = config_with_lookup(source, pairs);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    router
        .catalog_snapshot()
        .models
        .iter()
        .map(|deployment| {
            let id = deployment.id().map(str::to_owned);
            (deployment.model_name.clone(), id)
        })
        .collect()
}

fn generated(name: &str, extra: &[(&str, &str)]) -> String {
    generate_model_id(name, &openai_params(extra))
}

#[tokio::test]
async fn declared_id_missing_on_a_reservation_skips_it_with_attribution_on() {
    assert_eq!(
        installed(&two_models(""), &[ATTRIBUTION_ON]).await,
        vec![(
            "known-model".to_owned(),
            Some(generated("known-model", &[]))
        )]
    );
}

#[tokio::test]
async fn declared_id_missing_on_a_reservation_only_warns_with_attribution_off() {
    assert_eq!(
        installed(&two_models(""), &[]).await,
        vec![
            (
                "known-model".to_owned(),
                Some(generated("known-model", &[]))
            ),
            (
                "reserved-model".to_owned(),
                Some(generated("reserved-model", &[]))
            ),
        ]
    );
}

#[tokio::test]
async fn declared_id_equal_to_a_generated_one_leaves_the_reservation_registered() {
    let taken = generated("known-model", &[]);
    let id_line = format!("      id: \"{taken}\"\n");
    assert_eq!(
        installed(&two_models(&id_line), &[ATTRIBUTION_ON]).await,
        vec![
            ("known-model".to_owned(), Some(taken.clone())),
            ("reserved-model".to_owned(), Some(taken)),
        ]
    );
}

// the router reads timeout as the number 30.0, so an id hashed again from it would differ from boot's hash of the text "30"
#[tokio::test]
async fn declared_id_absent_keeps_the_id_boot_generated_from_the_resolved_text() {
    let source = "model_list:\n  - model_name: timeout-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: oracle-key\n      timeout: os.environ/TIMEOUT\n";
    assert_eq!(
        installed(source, &[("TIMEOUT", "30")]).await,
        vec![(
            "timeout-model".to_owned(),
            Some(generated("timeout-model", &[("timeout", "30")]))
        )]
    );
}

#[rstest]
#[case::references("os.environ/PTU_COUNT", "os.environ/PTU_RATE")]
#[case::literals("2", "3.5")]
#[tokio::test]
async fn ptu_values_reach_the_router_as_numbers(#[case] count: &str, #[case] rate: &str) {
    let source = format!(
        "model_list:\n  - model_name: ptu-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: oracle-key\n    model_info:\n      id: ptu-id\n      ptu_count: {count}\n      cost_per_ptu_per_hour: {rate}\n      ptu_effective_from: \"2026-01-01T00:00:00Z\"\n"
    );
    let pairs = [("PTU_COUNT", "2"), ("PTU_RATE", "3.5")];
    let env = BootEnv::new(environment(&pairs));
    let mut config = config_with_lookup(&source, &pairs);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let info = &snapshot.models[0].model_info;
    assert_eq!(
        info.get("ptu_count"),
        Some(&Json::Number(Number::from(2_i64)))
    );
    assert_eq!(
        info.get("cost_per_ptu_per_hour"),
        Some(&Json::Number(Number::from_f64(3.5).unwrap()))
    );
}
