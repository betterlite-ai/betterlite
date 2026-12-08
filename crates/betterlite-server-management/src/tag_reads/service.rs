use std::collections::BTreeSet;

use betterlite_analytics::daily_metrics::{DailySpendMetadata, DailySpendPage};
use betterlite_db::budget_permission_rows::Timestamp;
use chrono::NaiveDate;

use crate::organization_activity::DailyActivityFailure;
use crate::scim_projections::timestamps::isoformat;
use crate::tag_reads::decode::{TagDailyQuery, TagListQuery};
use crate::tag_reads::error::TagReadError;
use crate::tag_reads::ports::{TagDailyActivity, TagDailyActivityRequest, TagReadStore};
use crate::tag_reads::records::{
    DYNAMIC_TAG_DESCRIPTION, DynamicTagEntry, DynamicTagGroup, TagInfoResponse, TagListEntry,
};
use crate::tag_reads::scope::{
    TagApiKeyFilter, TagReadCaller, daily_api_key_filter, tag_list_scope,
};
use crate::ui_settings_routes::decode::list_repr;

const DATE_PAIR_MESSAGE: &str = "start_date and end_date must be provided together";
const DATE_ORDER_MESSAGE: &str = "start_date must be on or before end_date";

// info_tag: the requested names must all resolve, and a miss is the catch block's 500, not FastAPI's 404.
pub async fn info_tags(
    store: &dyn TagReadStore,
    names: Vec<String>,
) -> Result<TagInfoResponse, TagReadError> {
    let rows = store.stored_tags(Some(names.as_slice())).await?;
    let found: BTreeSet<&str> = rows.iter().map(|row| row.tag_name.as_str()).collect();
    let missing: Vec<String> = names
        .iter()
        .filter(|name| !found.contains(name.as_str()))
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(TagReadError::Internal {
            message: format!("404: Tags not found: {}", list_repr(&missing)),
        });
    }
    let mut response = TagInfoResponse::new();
    for row in rows {
        let entry = row.into_entry()?;
        response.insert(entry.name.clone(), entry);
    }
    Ok(response)
}

// list_tags: dynamic groups first, then the stored lookup the same scope narrows, stored rows first.
pub async fn list_tags(
    store: &dyn TagReadStore,
    caller: &TagReadCaller,
    query: TagListQuery,
) -> Result<Vec<TagListEntry>, TagReadError> {
    validate_list_dates(query.start_date.as_deref(), query.end_date.as_deref())?;
    let scope = tag_list_scope(store, caller).await?;
    let groups = store
        .dynamic_tag_groups(
            scope.as_deref(),
            query.start_date.as_deref(),
            query.end_date.as_deref(),
        )
        .await?;
    let used: Vec<String> = groups
        .iter()
        .filter(|group| !group.tag.is_empty())
        .map(|group| group.tag.clone())
        .collect();
    if scope.is_some() && used.is_empty() {
        return Ok(Vec::new());
    }
    let stored_filter = scope.as_ref().map(|_| used.as_slice());
    let stored_rows = store.stored_tags(stored_filter).await?;
    let mut stored_names = BTreeSet::new();
    let mut entries = Vec::new();
    for row in stored_rows {
        stored_names.insert(row.tag_name.clone());
        entries.push(TagListEntry::Stored(row.into_entry()?));
    }
    for group in groups {
        if !stored_names.contains(&group.tag) {
            entries.push(TagListEntry::Dynamic(dynamic_entry(group)));
        }
    }
    Ok(entries)
}

fn dynamic_entry(group: DynamicTagGroup) -> DynamicTagEntry {
    DynamicTagEntry {
        name: group.tag,
        description: DYNAMIC_TAG_DESCRIPTION,
        models: None,
        created_at: group
            .created_at
            .map(|time| isoformat(Timestamp::Aware(time.utc().fixed_offset()))),
        updated_at: group
            .updated_at
            .map(|time| isoformat(Timestamp::Aware(time.utc().fixed_offset()))),
    }
}

// get_tag_daily_activity: the key filter is resolved first, and an empty list denies every row.
pub async fn tag_daily_activity(
    store: &dyn TagReadStore,
    caller: &TagReadCaller,
    query: TagDailyQuery,
    activity: &dyn TagDailyActivity,
) -> Result<DailySpendPage, TagReadError> {
    let filter = daily_api_key_filter(store, caller, query.api_key_hash.as_deref()).await?;
    if matches!(&filter, TagApiKeyFilter::Keys(keys) if keys.is_empty()) {
        return Ok(DailySpendPage {
            results: Vec::new(),
            metadata: DailySpendMetadata::default(),
        });
    }
    let request = TagDailyActivityRequest {
        tags: split_tags(query.tags.as_deref()),
        start_date: query.start_date,
        end_date: query.end_date,
        model: query.model,
        api_key: filter,
        page: query.page,
        page_size: query.page_size,
    };
    activity
        .daily_activity(request)
        .await
        .map_err(|failure| match failure {
            DailyActivityFailure::InvalidDate { reason } => {
                TagReadError::ActivityBadRequest { message: reason }
            }
            DailyActivityFailure::Failed { message } => TagReadError::ActivityFailed { message },
        })
}

// Python's `tags.split(",") if tags else None`: no trim, no deduplication, no dropped empty segment.
fn split_tags(tags: Option<&str>) -> Option<Vec<String>> {
    tags.filter(|text| !text.is_empty())
        .map(|text| text.split(',').map(str::to_owned).collect())
}

// _validate_tag_list_date_range: both dates or neither, YYYY-MM-DD, start on or before end.
fn validate_list_dates(
    start_date: Option<&str>,
    end_date: Option<&str>,
) -> Result<(), TagReadError> {
    if start_date.is_some() != end_date.is_some() {
        return Err(TagReadError::BadRequest {
            message: String::from(DATE_PAIR_MESSAGE),
        });
    }
    let (Some(start), Some(end)) = (start_date, end_date) else {
        return Ok(());
    };
    let start = parse_list_date(start)?;
    let end = parse_list_date(end)?;
    if start > end {
        return Err(TagReadError::BadRequest {
            message: String::from(DATE_ORDER_MESSAGE),
        });
    }
    Ok(())
}

fn parse_list_date(text: &str) -> Result<NaiveDate, TagReadError> {
    parse_calendar_date(text).ok_or_else(|| TagReadError::BadRequest {
        message: format!(
            "Invalid date format, expected YYYY-MM-DD: time data '{text}' does not match format '%Y-%m-%d'"
        ),
    })
}

// Python's %Y-%m-%d: exactly four year digits, then one or two digits for the month and the day.
fn parse_calendar_date(text: &str) -> Option<NaiveDate> {
    let mut parts = text.split('-');
    let year = parts.next()?;
    let month = parts.next()?;
    let day = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let year = four_digit_year(year)?;
    let month = decimal_digits(month, 2_usize)?;
    let day = decimal_digits(day, 2_usize)?;
    NaiveDate::from_ymd_opt(year, u32::try_from(month).ok()?, u32::try_from(day).ok()?)
}

// CPython's %Y pattern is \d\d\d\d, and datetime rejects the year 0 after strptime matches it.
fn four_digit_year(text: &str) -> Option<i32> {
    if text.len() != 4 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<i32>().ok().filter(|year| *year >= 1)
}

fn decimal_digits(text: &str, max_digits: usize) -> Option<i32> {
    if text.is_empty() || text.len() > max_digits || !text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    text.parse().ok()
}
