use betterlite_analytics::canonical_date::parse_canonical_date_range;

use crate::team_activity::error::TeamActivityError;

// the aggregated endpoint has no pagination to bound its work, so ranges wider than the UI requests are refused
pub const MAX_AGGREGATED_RANGE_DAYS: i64 = 400;

// aggregated_date_range_error: B3090's canonical parsing, then the reversed and width checks
pub fn aggregated_date_range_error(
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> Result<(), TeamActivityError> {
    let range = parse_canonical_date_range(start_date, end_date).map_err(|range| {
        TeamActivityError::BadRequest {
            message: range.reason,
        }
    })?;
    if range.end < range.start {
        return Err(TeamActivityError::BadRequest {
            message: "end_date must be on or after start_date".to_owned(),
        });
    }
    if range.end.signed_duration_since(range.start).num_days() > MAX_AGGREGATED_RANGE_DAYS {
        return Err(TeamActivityError::BadRequest {
            message: format!("Date range must be at most {MAX_AGGREGATED_RANGE_DAYS} days"),
        });
    }
    Ok(())
}

// get_team_spend_by_user's query, and the values it keeps once the range and team filters pass
#[derive(Debug, Clone, Copy, Default)]
pub struct SpendByUserQuery<'query> {
    pub team_ids: Option<&'query str>,
    pub start_date: Option<&'query str>,
    pub end_date: Option<&'query str>,
}

#[derive(Debug, Clone, Copy)]
pub struct ValidatedSpendByUser<'query> {
    pub start_date: &'query str,
    pub end_date: &'query str,
    pub team_ids: &'query str,
}

// the source checks the database, then the date range, then team_ids, before it resolves the scope
pub fn validate_spend_by_user(
    query: SpendByUserQuery<'_>,
) -> Result<ValidatedSpendByUser<'_>, TeamActivityError> {
    aggregated_date_range_error(query.start_date, query.end_date)?;
    let Some(team_ids) = query.team_ids.filter(|text| !text.is_empty()) else {
        return Err(TeamActivityError::BadRequest {
            message: "Please provide team_ids".to_owned(),
        });
    };
    let (Some(start_date), Some(end_date)) = (query.start_date, query.end_date) else {
        return Err(TeamActivityError::BadRequest {
            message: "Please provide start_date and end_date".to_owned(),
        });
    };
    Ok(ValidatedSpendByUser {
        start_date,
        end_date,
        team_ids,
    })
}
