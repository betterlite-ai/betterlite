use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_models::decisions::Json;
use betterlite_server_management::model_alerts::key_event::{KeyEventAlerts, VirtualKeyEvent};
use indexmap::IndexMap;

use super::support::{Webhook, route_alerts};
use crate::alerting::bindings::ports::RuntimeAlertSender;
use crate::routes::tests::{empty_config, state_for};

const KEY_CREATED_TEXT: &str = "\n\nMessage: `Virtual Key Created`\n*Action Done by:*\ncreated_by_user_id: `admin-1`\ncreated_by_user_role: `proxy_admin`\ncreated_by_key_alias: `None`\n\n*Arguments passed:*\nkey_alias: `ops-key`\n";

#[tokio::test]
async fn a_key_event_reaches_the_webhook_through_the_server_runtime() {
    let webhook = Webhook::start().await;
    let state = state_for(&empty_config());
    let logging = &state.shared.proxy_logging;
    let url = format!("{}/management", webhook.base);
    let created = [AlertType::NewVirtualKeyCreated];
    route_alerts(logging, created.to_vec(), &created, &url);
    let alerts = KeyEventAlerts {
        sender: RuntimeAlertSender {
            runtime: logging.slack_alerting(),
        },
    };
    let key_event = VirtualKeyEvent {
        created_by_user_id: "admin-1".to_owned(),
        created_by_user_role: "proxy_admin".to_owned(),
        created_by_key_alias: None,
        request_kwargs: IndexMap::from([(
            "key_alias".to_owned(),
            Json::Text("ops-key".to_owned()),
        )]),
    };
    alerts
        .send_virtual_key_event_slack(
            &key_event,
            AlertType::NewVirtualKeyCreated,
            "Virtual Key Created",
        )
        .await;
    let _report = logging
        .slack_alerting()
        .snapshot()
        .delivery
        .async_send_batch()
        .await;
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    assert_eq!(posts[0].path, "/management");
    assert_eq!(posts[0].content_type.as_deref(), Some("application/json"));
    let text = &posts[0].text;
    assert!(
        text.starts_with("Alert type: `new_virtual_key_created`\nLevel: `High`\nTimestamp: `"),
        "{text}"
    );
    assert!(text.ends_with(KEY_CREATED_TEXT), "{text}");
}

#[tokio::test]
async fn only_the_enabled_management_alert_reaches_the_webhook() {
    let webhook = Webhook::start().await;
    let state = state_for(&empty_config());
    let logging = &state.shared.proxy_logging;
    let url = format!("{}/management", webhook.base);
    let routed = [AlertType::NewVirtualKeyCreated, AlertType::NewTeamCreated];
    route_alerts(logging, vec![AlertType::NewTeamCreated], &routed, &url);
    let alerts = KeyEventAlerts {
        sender: RuntimeAlertSender {
            runtime: logging.slack_alerting(),
        },
    };
    let key_event = VirtualKeyEvent {
        created_by_user_id: "admin-1".to_owned(),
        created_by_user_role: "proxy_admin".to_owned(),
        created_by_key_alias: Some("admin-key".to_owned()),
        request_kwargs: IndexMap::new(),
    };
    alerts
        .send_virtual_key_event_slack(
            &key_event,
            AlertType::NewVirtualKeyCreated,
            "Virtual Key Created",
        )
        .await;
    alerts
        .send_virtual_key_event_slack(&key_event, AlertType::NewTeamCreated, "Team Created")
        .await;
    let _report = logging
        .slack_alerting()
        .snapshot()
        .delivery
        .async_send_batch()
        .await;
    let posts = webhook.finish(1_usize).await;
    assert_eq!(posts.len(), 1_usize, "{posts:?}");
    let text = &posts[0].text;
    assert!(
        text.starts_with("Alert type: `new_team_created`\nLevel: `High`\n"),
        "{text}"
    );
    assert!(
        text.ends_with("\n\nMessage: `Team Created`\n*Action Done by:*\ncreated_by_user_id: `admin-1`\ncreated_by_user_role: `proxy_admin`\ncreated_by_key_alias: `admin-key`\n\n*Arguments passed:*\n"),
        "{text}"
    );
}
