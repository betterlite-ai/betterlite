use std::sync::Arc;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_spend::key_spend_reset::error::KeySpendResetError;
use betterlite_server_spend::key_spend_reset::eviction::AuthEviction;
use betterlite_server_spend::key_spend_reset::ports::KeyRows;
use betterlite_server_spend::key_spend_reset::record::{
    BudgetRelation, KeyRecord, ResetSpendResponse, UpdatedKey,
};
use betterlite_server_spend::key_spend_reset::service::{KeySpendReset, ResetCall};
use betterlite_server_spend::key_spend_reset::value::reset_request;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use serde_json::{Value, json};
use tokio::runtime::Builder;

use self::fixtures::fakes::{
    EventLog, FakeRows, FakeSpend, FakeTeams, FakeTransport, FixedClock, RecordingAuth,
};
use self::fixtures::input::{Input, Record, Team};

mod fixtures;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let value = runtime.block_on(scenario(input))?;
        Ok(value)
    }
}

async fn scenario(input: &Input) -> Result<Value, Box<HelperError>> {
    let log = Arc::new(EventLog::default());
    let reset_to = reset_request(&JsonData::Object(input.body.clone())).or_value_error()?;
    let caller = team_caller(input)?;
    let team = input.team.as_ref().map(team_object).transpose()?;
    let record = input.record.as_ref().map(key_record);
    let updated = updated_key(input);
    let rows = FakeRows {
        record,
        updated,
        fail_find: input.fail_find,
        fail_windows: input.fail_windows,
        log: Arc::clone(&log),
    };
    let teams = FakeTeams {
        team,
        log: Arc::clone(&log),
    };
    let spend = Arc::new(FakeSpend {
        fail_redis: input.fail_redis,
        log: Arc::clone(&log),
    });
    let transport = Arc::new(FakeTransport {
        log: Arc::clone(&log),
    });
    let auth = Arc::new(RecordingAuth {
        log: Arc::clone(&log),
    });
    let clock = FixedClock {
        at: moment(&input.now)?,
    };
    let invalidation = AuthInvalidation {
        auth,
        usage: None,
        spend: spend.clone(),
        transport: transport.clone(),
        clock: Arc::new(FixedClock { at: clock.at }),
        access_group_ttl: 0.0,
    };
    let eviction = AuthEviction {
        invalidation: &invalidation,
    };
    let timezone = TimeZoneDatabase::from_env();
    let reset = KeySpendReset {
        rows: input.database.then_some(&rows as &dyn KeyRows),
        teams: &teams,
        spend: invalidation.spend.as_ref(),
        transport: invalidation.transport.as_ref(),
        eviction: &eviction,
        clock: &clock,
        timezone: &timezone,
    };
    let outcome = reset
        .reset(
            &caller,
            &ResetCall {
                key: &input.key,
                reset_to,
                changed_by: None,
            },
        )
        .await;
    let events = serde_json::to_value(log.events())?;
    match outcome {
        Ok(response) => Ok(view(200, success_body(response)?, events)),
        Err(error) => {
            let (status, body) = error_body(&error);
            Ok(view(status, body, events))
        }
    }
}

fn view(status: u16, body: Value, events: Value) -> Value {
    json!({"status": status, "body": body, "events": events})
}

fn success_body(response: ResetSpendResponse) -> Result<Value, Box<HelperError>> {
    Ok(serde_json::to_value(response)?)
}

// The caller the auth middleware resolved: its user_id and the role the route's authorization reads.
fn team_caller(input: &Input) -> Result<TeamCaller, Box<HelperError>> {
    let role = match input.caller.user_role.as_deref() {
        None => None,
        Some(role) => Some(role.parse::<UserRole>().or_value_error()?),
    };
    Ok(TeamCaller {
        user_id: input.caller.user_id.clone(),
        user_role: role,
        team_id: None,
        team_service_account: false,
    })
}

fn moment(now: &str) -> Result<DateTime<Utc>, Box<HelperError>> {
    Ok(DateTime::parse_from_rfc3339(now)
        .or_value_error()?
        .with_timezone(&Utc))
}

fn key_record(record: &Record) -> KeyRecord {
    KeyRecord {
        spend: record.spend,
        max_budget: record.max_budget,
        team_id: record.team_id.clone(),
        budget_limits: record.budget_limits.clone(),
        litellm_budget_table: record.budget_max_budget.map(|max_budget| BudgetRelation {
            max_budget: Some(max_budget),
        }),
    }
}

// The updated row the source reads max_budget and budget_reset_at from, or None when the update returns nothing.
fn updated_key(input: &Input) -> Option<UpdatedKey> {
    if input.fail_spend {
        return None;
    }
    input.record.as_ref().map(|record| UpdatedKey {
        max_budget: record.max_budget,
        budget_reset_at: None,
    })
}

// The team row get_team_object reads: its id and the roster is_team_admin matches.
fn team_object(team: &Team) -> Result<LiteLLMTeamTableCachedObj, Box<HelperError>> {
    let members: Vec<Value> = team
        .admins
        .iter()
        .map(|admin| json!({"user_id": admin, "role": "admin"}))
        .collect();
    let wire = json!({"team_id": team.team_id.as_str(), "members_with_roles": members});
    Ok(serde_json::from_value(wire)?)
}

// The route's except HTTPException: raise leaves detail.error; its final except is B2400's internal_server_error.
fn error_body(error: &KeySpendResetError) -> (u16, Value) {
    match error {
        KeySpendResetError::Team(lookup) => team_body(lookup, error),
        other => match other.status() {
            Some(status) => (status, detail_body(other)),
            None => (500, proxy_body(other)),
        },
    }
}

fn team_body(lookup: &TeamLookupError, error: &KeySpendResetError) -> (u16, Value) {
    match lookup.http() {
        Some((status, Detail::Error)) => (status, detail_body(error)),
        Some((status, Detail::Text)) => (status, json!({"detail": error.to_string()})),
        None => (500, proxy_body(error)),
    }
}

fn detail_body(error: &KeySpendResetError) -> Value {
    json!({"detail": {"error": error.to_string()}})
}

fn proxy_body(error: &KeySpendResetError) -> Value {
    json!({
        "error": {
            "message": error.to_string(),
            "type": "internal_server_error",
            "param": null,
            "code": "500",
        }
    })
}
