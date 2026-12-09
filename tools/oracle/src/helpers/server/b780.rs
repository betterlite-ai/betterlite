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
use betterlite_server_spend::key_spend_reset::record::{
    BudgetRelation, KeyRecord, ResetSpendResponse, UpdatedKey,
};
use betterlite_server_spend::key_spend_reset::service::{KeySpendReset, ResetCall};
use betterlite_server_spend::key_spend_reset::value::reset_request;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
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

// Every collaborator the reset runs against, built from the case input.
struct Fakes {
    log: Arc<EventLog>,
    rows: FakeRows,
    teams: FakeTeams,
    invalidation: AuthInvalidation,
    clock: FixedClock,
    timezone: TimeZoneDatabase,
}

impl Fakes {
    fn build(input: &Input) -> Result<Self, Box<HelperError>> {
        let log = Arc::new(EventLog::default());
        let clock = FixedClock {
            at: moment(&input.now)?,
        };
        let rows = FakeRows {
            record: input.record.as_ref().map(key_record),
            updated: updated_key(input),
            fail_find: input.fail_find.0,
            fail_windows: input.fail_windows.0,
            log: Arc::clone(&log),
        };
        let teams = FakeTeams {
            team: input.team.as_ref().map(team_object).transpose()?,
            log: Arc::clone(&log),
        };
        let invalidation = Self::build_invalidation(&log, input, clock);
        Ok(Self {
            log,
            rows,
            teams,
            invalidation,
            clock,
            timezone: TimeZoneDatabase::from_env(),
        })
    }

    fn build_invalidation(
        log: &Arc<EventLog>,
        input: &Input,
        clock: FixedClock,
    ) -> AuthInvalidation {
        AuthInvalidation {
            auth: Arc::new(RecordingAuth {
                log: Arc::clone(log),
            }),
            usage: None,
            spend: Arc::new(FakeSpend {
                fail_redis: input.fail_redis.0,
                log: Arc::clone(log),
            }),
            transport: Arc::new(FakeTransport {
                log: Arc::clone(log),
            }),
            clock: Arc::new(clock),
            access_group_ttl: 0.0,
        }
    }

    async fn run(
        &self,
        input: &Input,
        caller: &TeamCaller,
        reset_to: Decimal,
    ) -> Result<ResetSpendResponse, KeySpendResetError> {
        let eviction = AuthEviction {
            invalidation: &self.invalidation,
        };
        let reset = KeySpendReset {
            rows: input.database.0.then_some(&self.rows),
            teams: &self.teams,
            spend: self.invalidation.spend.as_ref(),
            transport: self.invalidation.transport.as_ref(),
            eviction: &eviction,
            clock: &self.clock,
            timezone: &self.timezone,
        };
        reset
            .reset(
                caller,
                &ResetCall {
                    key: &input.key,
                    reset_to,
                    changed_by: None,
                },
            )
            .await
    }
}

async fn scenario(input: &Input) -> Result<Value, Box<HelperError>> {
    let fakes = Fakes::build(input)?;
    let reset_to = reset_request(&JsonData::Object(input.body.clone())).or_value_error()?;
    let caller = team_caller(input)?;
    let outcome = fakes.run(input, &caller, reset_to).await;
    let events = serde_json::to_value(fakes.log.events())?;
    answer(outcome, events)
}

fn answer(
    outcome: Result<ResetSpendResponse, KeySpendResetError>,
    events: Value,
) -> Result<Value, Box<HelperError>> {
    match outcome {
        Ok(response) => Ok(json!({
            "status": 200_i32,
            "body": serde_json::to_value(response)?,
            "events": events,
        })),
        Err(error) => {
            let (status, body) = error_body(&error);
            Ok(json!({"status": status, "body": body, "events": events}))
        }
    }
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
    if input.fail_spend.0 {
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
    if let KeySpendResetError::Team(lookup) = error {
        return team_body(lookup, error);
    }
    let Some(status) = error.status() else {
        return (500, proxy_body(error));
    };
    (status, json!({"detail": {"error": error.to_string()}}))
}

fn team_body(lookup: &TeamLookupError, error: &KeySpendResetError) -> (u16, Value) {
    let Some((status, detail)) = lookup.http() else {
        return (500, proxy_body(error));
    };
    match detail {
        Detail::Error => (status, json!({"detail": {"error": error.to_string()}})),
        Detail::Text => (status, json!({"detail": error.to_string()})),
    }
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
