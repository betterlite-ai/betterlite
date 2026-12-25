use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntityQuery {
    pub entity_ids: Option<Vec<String>>,
    pub exclude_entity_ids: Vec<String>,
    pub api_key_hash: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub model: Option<String>,
    pub timezone_offset_minutes: Option<i64>,
    pub include_current_utc_day: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UserQueryParams {
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, rename = "api_key")]
    pub api_key_hash: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub timezone: Option<i64>,
    #[serde(default)]
    pub include_current_utc_day: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TeamQueryParams {
    #[serde(default)]
    pub team_ids: Option<String>,
    #[serde(default)]
    pub start_date: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default, rename = "api_key")]
    pub api_key_hash: Option<String>,
    #[serde(default)]
    pub exclude_team_ids: Option<String>,
    #[serde(default)]
    pub timezone: Option<i64>,
}

pub const USER_START_DATE_DESCRIPTION: &str = "Start date in YYYY-MM-DD format";
pub const USER_END_DATE_DESCRIPTION: &str = "End date in YYYY-MM-DD format";
pub const USER_MODEL_DESCRIPTION: &str = "Filter by specific model";
pub const USER_API_KEY_DESCRIPTION: &str = "Filter by specific API key";
pub const USER_USER_ID_DESCRIPTION: &str = "Filter by specific user ID. Admins can filter by any user or omit for global view. Non-admins must provide their own user_id.";
pub const USER_TIMEZONE_DESCRIPTION: &str = "Timezone offset in minutes from UTC (e.g., 480 for PST). Matches JavaScript's Date.getTimezoneOffset() convention.";
pub const USER_CURRENT_DAY_DESCRIPTION: &str = "When the range ends on the caller's current local day, extend it to today's UTC bucket so spend written after the caller's local midnight (in UTC terms) is included. Requires the timezone parameter. Historical ranges are never extended.";

#[must_use]
pub fn split_ids(value: Option<&str>) -> Option<Vec<String>> {
    value
        .filter(|text| !text.is_empty())
        .map(|text| text.split(',').map(str::to_owned).collect())
}

#[must_use]
pub fn split_excluded_ids(value: Option<&str>) -> Vec<String> {
    let Some(ids) = split_ids(value) else {
        return Vec::new();
    };
    ids
}

#[must_use]
pub fn user_entity_query(params: UserQueryParams) -> EntityQuery {
    let entity_ids = params.user_id.map(|user_id| vec![user_id]);
    EntityQuery {
        entity_ids,
        exclude_entity_ids: Vec::new(),
        api_key_hash: params.api_key_hash,
        start_date: params.start_date,
        end_date: params.end_date,
        model: params.model,
        timezone_offset_minutes: params.timezone,
        include_current_utc_day: params.include_current_utc_day,
    }
}

#[must_use]
pub fn team_entity_query(params: TeamQueryParams) -> EntityQuery {
    let entity_ids = split_ids(params.team_ids.as_deref());
    let exclude_entity_ids = split_excluded_ids(params.exclude_team_ids.as_deref());
    EntityQuery {
        entity_ids,
        exclude_entity_ids,
        api_key_hash: params.api_key_hash,
        start_date: params.start_date,
        end_date: params.end_date,
        model: params.model,
        timezone_offset_minutes: params.timezone,
        include_current_utc_day: false,
    }
}
