use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::router_runtime_settings::RouterRuntimeSettings;

use crate::deployment_sync::ports::DeploymentRouter as _;

use super::{build, deployment, json, router, target_error, update};

#[test]
fn applied_router_settings_row_lands_on_the_live_router() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")]));
    let mut runtime = RouterRuntimeSettings::default();
    update(
        &port,
        &mut runtime,
        &[
            ("cooldown_time", "60"),
            ("num_retries", "3"),
            ("fallbacks", r#"[{"chat":["backup"]}]"#),
        ],
    )
    .unwrap();
    let applied = handle.get().unwrap().applied_settings();
    assert_eq!(applied.cooldown_time, Some(Seconds(60.0_f64)));
    assert_eq!(applied.num_retries, Some(3_i64));
    let fallbacks = serde_json::to_value(applied.fallbacks.as_ref().unwrap()).unwrap();
    assert_eq!(fallbacks, json(r#"[{"chat":["backup"]}]"#));
    assert_eq!(applied.allowed_fails, None);
}

#[test]
fn applied_values_keep_the_earlier_update_when_the_next_one_names_other_keys() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")]));
    let mut runtime = RouterRuntimeSettings::default();
    update(&port, &mut runtime, &[("cooldown_time", "60")]).unwrap();
    update(&port, &mut runtime, &[("allowed_fails", "2")]).unwrap();
    let applied = handle.get().unwrap().applied_settings();
    assert_eq!(applied.cooldown_time, Some(Seconds(60.0_f64)));
    assert_eq!(applied.allowed_fails, Some(2_u32));
}

#[test]
fn applied_values_refuse_a_fallback_chain_that_does_not_parse() {
    let (handle, port) = router();
    port.build(build(vec![deployment("chat", "dep-a")]));
    let mut runtime = RouterRuntimeSettings::default();
    let (name, _message) = target_error(update(
        &port,
        &mut runtime,
        &[("fallbacks", r#"[{"chat":"backup"}]"#)],
    ));
    assert_eq!(name, "fallbacks");
    assert_eq!(handle.get().unwrap().applied_settings().fallbacks, None);
}
