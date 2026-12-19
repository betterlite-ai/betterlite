use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;

use crate::user_info::keys::{KeyOptions, process_keys};

use super::support::{json, key, team};

#[test]
fn key_master_exact_boolean() {
    let keys = vec![
        key(json!({"token": "master-hash", "user_id": "u1"})),
        key(json!({"token": "other-hash", "user_id": "u1"})),
    ];
    let enabled = KeyOptions {
        master_key_hash: Some("master-hash"),
        disable_master_key_return: true,
    };
    let kept = process_keys(Some(&keys), None, &enabled).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["token"], json!("other-hash"));
    let disabled = KeyOptions {
        master_key_hash: Some("master-hash"),
        disable_master_key_return: false,
    };
    assert_eq!(process_keys(Some(&keys), None, &disabled).unwrap().len(), 2);
    let other_master = KeyOptions {
        master_key_hash: Some("different-hash"),
        disable_master_key_return: true,
    };
    assert_eq!(
        process_keys(Some(&keys), None, &other_master)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn key_ui_session_filtered() {
    let mut ui = json!({"token": "ui", "user_id": "u1"});
    ui["team_id"] = JsonValue::String(String::from(UI_TEAM_ID));
    let keys = vec![
        key(ui),
        key(json!({"token": "normal", "user_id": "u1", "team_id": "t1"})),
    ];
    let options = KeyOptions {
        master_key_hash: None,
        disable_master_key_return: false,
    };
    let kept = process_keys(Some(&keys), None, &options).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["token"], json!("normal"));
    assert!(process_keys(None, None, &options).unwrap().is_empty());
}

#[test]
fn key_dump_fallback() {
    let record = key(json!({
        "token": "hash-1",
        "user_id": "u1",
        "key_alias": "alias",
        "metadata": {"team": "core"},
        "models": ["gpt-4"]
    }));
    let options = KeyOptions {
        master_key_hash: None,
        disable_master_key_return: false,
    };
    let kept = process_keys(Some(&[record]), None, &options).unwrap();
    assert_eq!(kept[0]["key_alias"], json!("alias"));
    assert_eq!(kept[0]["metadata"]["team"], json!("core"));
    assert_eq!(kept[0]["models"], json!(["gpt-4"]));
    assert_eq!(kept[0]["team_alias"], json!("None"));
}

#[test]
fn key_alias_null_vs_string() {
    let teams = vec![
        team(json!({"team_id": "t1", "team_alias": "alpha"})),
        team(json!({"team_id": "t2"})),
    ];
    let keys = vec![
        key(json!({"token": "k1", "team_id": "t1"})),
        key(json!({"token": "k2", "team_id": "t2"})),
        key(json!({"token": "k3", "team_id": "t3"})),
        key(json!({"token": "k4"})),
    ];
    let options = KeyOptions {
        master_key_hash: None,
        disable_master_key_return: false,
    };
    let kept = process_keys(Some(&keys), Some(&teams), &options).unwrap();
    assert_eq!(kept[0]["team_alias"], json!("alpha"));
    assert_eq!(kept[1]["team_alias"], json!(null));
    assert_eq!(kept[2]["team_alias"], json!(null));
    assert_eq!(kept[3]["team_alias"], json!("None"));
}
