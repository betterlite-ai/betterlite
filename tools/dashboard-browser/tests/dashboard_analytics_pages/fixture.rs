use std::collections::BTreeMap;

use betterlite_postgres_fixture::dashboard::payload::JsonPayload;
use betterlite_postgres_fixture::dashboard::{DashboardSeed, SpendLogSeed};
use betterlite_postgres_fixture::finops::FinOpsSeed;
use betterlite_postgres_fixture::finops::model::KeyMetadataRow;
use betterlite_postgres_fixture::seed::{CallerRole, FixtureSeed, KeyRow, TeamRow, UserRow};
use secrecy::SecretString;

use crate::daily::{group_days, user_days};
use crate::seed::admin_seed;

// alpha-chat and beta-chat carry the log rows, ui-model and ui-review the prices, gpt-4o-mini the mocked usage chat.
pub(crate) const CONFIG: &str = "model_list:
  - model_name: alpha-chat
    litellm_params: {model: openai/alpha-backend, api_key: sk-analytics-unused}
    model_info: {id: id-alpha}
  - model_name: beta-chat
    litellm_params: {model: openai/beta-backend, api_key: sk-analytics-unused}
    model_info: {id: id-beta}
  - model_name: ui-model
    litellm_params: {model: openai/ui-model, api_key: sk-analytics-unused, input_cost_per_token: 0.000002, output_cost_per_token: 0.000008}
  - model_name: ui-review
    litellm_params: {model: openai/ui-review, api_key: sk-analytics-unused, input_cost_per_token: 0.000001, output_cost_per_token: 0.000004}
  - model_name: gpt-4o-mini
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-analytics-unused}
litellm_settings:
  num_retries: 0
general_settings:
  password_policy_check_breached_passwords: false
";

const ONE_KEY: &str = "sk-dashboard-analytics-one";
const TWO_KEY: &str = "sk-dashboard-analytics-two";
const ALPHA: [&str; 3] = ["alpha-backend", "id-alpha", "alpha-chat"];
const BETA: [&str; 3] = ["beta-backend", "id-beta", "beta-chat"];

// The admin, B9741's two internal users with one aliased key each, Team A, the request logs and the daily rows.
pub(crate) fn analytics_seed() -> FixtureSeed {
    let admin = admin_seed();
    let members = [("u-one", "one@example.org"), ("u-two", "two@example.org")];
    FixtureSeed {
        users: admin
            .users
            .into_iter()
            .chain(members.map(|(user_id, email)| UserRow {
                user_id: user_id.to_owned(),
                user_email: Some(email.to_owned()),
                models: Vec::new(),
            }))
            .collect(),
        keys: vec![
            internal_key(ONE_KEY, "u-one"),
            internal_key(TWO_KEY, "u-two"),
        ],
        teams: vec![TeamRow {
            team_id: "team-a".to_owned(),
            team_alias: Some("Team A".to_owned()),
            models: Vec::new(),
            access_group_ids: Vec::new(),
            metadata: BTreeMap::new(),
        }],
        daily_usage: Some(user_days().into_iter().chain(group_days()).collect()),
        finops: Some(key_aliases()),
        dashboard: Some(DashboardSeed {
            logs: first_session().into_iter().chain(other_logs()).collect(),
            error_logs: Vec::new(),
        }),
        ..admin
    }
}

fn internal_key(token: &str, user_id: &str) -> KeyRow {
    KeyRow {
        token: SecretString::from(token),
        user_id: user_id.to_owned(),
        team_id: None,
        role: Some(CallerRole::InternalUser),
        blocked: None,
        expires: None,
        models: Vec::new(),
        allowed_routes: Vec::new(),
        access_group_ids: Vec::new(),
        project_id: None,
        metadata: BTreeMap::new(),
    }
}

// The aliases the top-key table, the old usage key picker and the log rows show.
fn key_aliases() -> FinOpsSeed {
    let aliases = [(ONE_KEY, "one-key"), (TWO_KEY, "two-key")];
    FinOpsSeed {
        organizations: Vec::new(),
        key_metadata: Vec::from(aliases.map(|(token, alias)| KeyMetadataRow {
            token: SecretString::from(token),
            key_alias: Some(alias.to_owned()),
            organization_id: None,
            team_organization_id: None,
        })),
        daily_usage: Vec::new(),
        config_rows: Vec::new(),
    }
}

// A flat JSON object of strings: the log metadata and one chat message.
fn strings(entries: &[(&str, &str)]) -> JsonPayload {
    JsonPayload::Object(
        entries
            .iter()
            .map(|&(name, value)| (name.to_owned(), JsonPayload::Text(value.to_owned())))
            .collect(),
    )
}

fn chat(messages: &[(&str, &str)]) -> JsonPayload {
    JsonPayload::Array(
        messages
            .iter()
            .map(|&(role, content)| strings(&[("role", role), ("content", content)]))
            .collect(),
    )
}

// A stored chat completion with one assistant answer.
fn reply(id: &str, model: &str, answer: &str) -> JsonPayload {
    let choice = BTreeMap::from([
        (
            "finish_reason".to_owned(),
            JsonPayload::Text("stop".to_owned()),
        ),
        (
            "message".to_owned(),
            strings(&[("role", "assistant"), ("content", answer)]),
        ),
    ]);
    JsonPayload::Object(BTreeMap::from([
        ("id".to_owned(), JsonPayload::Text(id.to_owned())),
        (
            "object".to_owned(),
            JsonPayload::Text("chat.completion".to_owned()),
        ),
        ("model".to_owned(), JsonPayload::Text(model.to_owned())),
        (
            "choices".to_owned(),
            JsonPayload::Array(vec![JsonPayload::Object(choice)]),
        ),
    ]))
}

// One successful openai completion; key 0 is u-one's one-key, key 1 u-two's two-key.
fn completion(
    request_id: &str,
    key_index: usize,
    user: &str,
    [model, id, group]: [&str; 3],
) -> SpendLogSeed {
    SpendLogSeed {
        request_id: request_id.to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: "now".to_owned(),
        end_time: "now".to_owned(),
        key_index,
        completion_start_time: None,
        request_duration_ms: None,
        model: Some(model.to_owned()),
        model_id: Some(id.to_owned()),
        model_group: Some(group.to_owned()),
        custom_llm_provider: Some("openai".to_owned()),
        user: Some(user.to_owned()),
        team_id: None,
        organization_id: None,
        end_user: None,
        session_id: None,
        status: Some("success".to_owned()),
        cache_hit: None,
        litellm_call_id: None,
        spend: "0".parse().expect("zero is a decimal"),
        total_tokens: 0,
        prompt_tokens: 0,
        completion_tokens: 0,
        metadata: Some(strings(&[
            ("user_api_key_alias", "one-key"),
            ("user_api_key_user_id", user),
        ])),
        request_tags: None,
        messages: None,
        response: None,
        proxy_server_request: None,
    }
}

// B9741's sess-one: u-one's two calls five minutes apart on 2026-07-23 (UTC).
fn first_session() -> [SpendLogSeed; 2] {
    let first = SpendLogSeed {
        start_time: "2026-07-23 01:00:00".to_owned(),
        end_time: "2026-07-23 01:00:02".to_owned(),
        session_id: Some("sess-one".to_owned()),
        spend: "0.5".parse().expect("a decimal spend"),
        total_tokens: 30,
        prompt_tokens: 10,
        completion_tokens: 20,
        messages: Some(chat(&[("user", "first question")])),
        response: Some(reply("chatcmpl-one-a", "alpha-backend", "first answer")),
        ..completion("one-a", 0, "u-one", ALPHA)
    };
    let second = SpendLogSeed {
        start_time: "2026-07-23 01:05:00".to_owned(),
        end_time: "2026-07-23 01:05:03".to_owned(),
        completion_start_time: Some("2026-07-23 01:05:01".to_owned()),
        session_id: Some("sess-one".to_owned()),
        cache_hit: Some("False".to_owned()),
        litellm_call_id: Some("call-one-b".to_owned()),
        spend: "0.25".parse().expect("a decimal spend"),
        total_tokens: 12,
        prompt_tokens: 4,
        completion_tokens: 8,
        request_tags: Some(JsonPayload::Array(vec![JsonPayload::Text(
            "support".to_owned(),
        )])),
        messages: Some(chat(&[("system", "be brief"), ("user", "second question")])),
        response: Some(reply("chatcmpl-one-b", "beta-backend", "second answer")),
        ..completion("one-b", 0, "u-one", BETA)
    };
    [first, second]
}

// u-two's row in the same window, and u-one's row from now, the one the default 24 hour window and a deep link find.
fn other_logs() -> [SpendLogSeed; 2] {
    let other = SpendLogSeed {
        start_time: "2026-07-23 01:30:00".to_owned(),
        end_time: "2026-07-23 01:30:02".to_owned(),
        session_id: Some("sess-two".to_owned()),
        spend: "1.0".parse().expect("a decimal spend"),
        total_tokens: 40,
        prompt_tokens: 15,
        completion_tokens: 25,
        metadata: Some(strings(&[
            ("user_api_key_alias", "two-key"),
            ("user_api_key_user_id", "u-two"),
        ])),
        messages: Some(chat(&[("user", "other caller")])),
        response: Some(reply("chatcmpl-two-x", "alpha-backend", "other answer")),
        ..completion("two-x", 1, "u-two", ALPHA)
    };
    let recent = SpendLogSeed {
        spend: "0.125".parse().expect("a decimal spend"),
        total_tokens: 6,
        prompt_tokens: 4,
        completion_tokens: 2,
        messages: Some(chat(&[("user", "what changed today")])),
        response: Some(reply("chatcmpl-recent", "alpha-backend", "nothing yet")),
        ..completion("recent-one", 0, "u-one", ALPHA)
    };
    [other, recent]
}
