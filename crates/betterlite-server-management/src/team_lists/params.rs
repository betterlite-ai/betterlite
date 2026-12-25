use crate::team_list_query::conditions::{TeamIdSearchMatch, TeamListFilters};

pub const DEFAULT_PAGE: i64 = 1;
pub const V2_DEFAULT_PAGE_SIZE: i64 = 10;
pub const UI_DEFAULT_PAGE_SIZE: i64 = 50;
pub const MIN_PAGE_SIZE: i64 = 1;
pub const MAX_PAGE_SIZE: i64 = 100;

// list_team_v2's query, after FastAPI's defaults
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Params {
    pub user_id: Option<String>,
    pub organization_id: Option<String>,
    pub team_id: Option<String>,
    pub team_alias: Option<String>,
    pub search: Option<String>,
    pub search_team_id_match: TeamIdSearchMatch,
    pub page: i64,
    pub page_size: i64,
    pub sort_by: Option<String>,
    pub sort_order: String,
    pub status: Option<String>,
}

impl Default for V2Params {
    fn default() -> Self {
        Self {
            user_id: None,
            organization_id: None,
            team_id: None,
            team_alias: None,
            search: None,
            search_team_id_match: TeamIdSearchMatch::Exact,
            page: DEFAULT_PAGE,
            page_size: V2_DEFAULT_PAGE_SIZE,
            sort_by: None,
            sort_order: String::from("asc"),
            status: None,
        }
    }
}

impl V2Params {
    #[must_use]
    pub fn filters(&self, use_deleted_table: bool) -> TeamListFilters {
        TeamListFilters {
            team_id: self.team_id.clone(),
            team_alias: self.team_alias.clone(),
            organization_id: self.organization_id.clone(),
            user_id: self.user_id.clone(),
            search: self.search.clone(),
            search_team_id_match: self.search_team_id_match,
            use_deleted_table,
        }
    }
}

// list_team's query: both filters optional, no pagination
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyParams {
    pub user_id: Option<String>,
    pub organization_id: Option<String>,
}

// ui_view_teams' query, after FastAPI's defaults
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiParams {
    pub team_id: Option<String>,
    pub team_alias: Option<String>,
    pub page: i64,
    pub page_size: i64,
}

impl Default for UiParams {
    fn default() -> Self {
        Self {
            team_id: None,
            team_alias: None,
            page: DEFAULT_PAGE,
            page_size: UI_DEFAULT_PAGE_SIZE,
        }
    }
}

// pydantic's int from text: one sign, digit groups joined by single underscores, and a fraction of zeros only
#[must_use]
pub fn pydantic_integer(text: &str) -> Option<i64> {
    let trimmed = text.trim();
    let unsigned = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    let (integral, fraction) = match unsigned.split_once('.') {
        Some((integral, fraction)) => (integral, Some(fraction)),
        None => (unsigned, None),
    };
    if fraction.is_some_and(|digits| digits.is_empty() || !digits.bytes().all(|byte| byte == b'0'))
    {
        return None;
    }
    if integral
        .split('_')
        .any(|group| group.is_empty() || !group.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let cleaned = integral.replace('_', "");
    let signed = if trimmed.starts_with('-') {
        format!("-{cleaned}")
    } else {
        cleaned
    };
    signed.parse::<i64>().ok()
}
