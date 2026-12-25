use betterlite_postgres_fixture::daily_usage::{DailyUsageRow, DailyUsageTable};

// A day of one entity on ui-model, every request successful; the rows below change what differs.
fn day(table: DailyUsageTable, id: &str, entity: &str, date: &str) -> DailyUsageRow {
    DailyUsageRow {
        table,
        id: id.to_owned(),
        entity_id: Some(entity.to_owned()),
        date: date.to_owned(),
        key_index: 0,
        model: Some("ui-model".to_owned()),
        custom_llm_provider: Some("openai".to_owned()),
        model_group: Some("ui-model".to_owned()),
        spend: "0".parse().expect("zero is a decimal"),
        prompt_tokens: 0,
        completion_tokens: 0,
        api_requests: 1,
        successful_requests: 1,
        failed_requests: 0,
    }
}

// B9742's window 2026-01-14 to 2026-01-16: u-one spends 1.25 and 2.75 on two days, u-two 9.00 with one failure.
pub(crate) fn user_days() -> [DailyUsageRow; 3] {
    let first = DailyUsageRow {
        spend: "1.25".parse().expect("a decimal spend"),
        prompt_tokens: 10,
        completion_tokens: 2,
        ..day(DailyUsageTable::User, "one-0114", "u-one", "2026-01-14")
    };
    let second = DailyUsageRow {
        model: Some("ui-review".to_owned()),
        model_group: Some("ui-review".to_owned()),
        spend: "2.75".parse().expect("a decimal spend"),
        prompt_tokens: 20,
        completion_tokens: 3,
        api_requests: 2,
        successful_requests: 2,
        ..day(DailyUsageTable::User, "one-0115", "u-one", "2026-01-15")
    };
    let other = DailyUsageRow {
        key_index: 1,
        spend: "9.0".parse().expect("a decimal spend"),
        prompt_tokens: 900,
        completion_tokens: 90,
        api_requests: 9,
        successful_requests: 8,
        failed_requests: 1,
        ..day(DailyUsageTable::User, "two-0115", "u-two", "2026-01-15")
    };
    [first, second, other]
}

// Team A and tag-a each spend 4.00 on 2026-01-15 through one-key.
pub(crate) fn group_days() -> [DailyUsageRow; 2] {
    [
        (DailyUsageTable::Team, "team-a"),
        (DailyUsageTable::Tag, "tag-a"),
    ]
    .map(|(table, entity)| DailyUsageRow {
        spend: "4.0".parse().expect("a decimal spend"),
        prompt_tokens: 40,
        completion_tokens: 4,
        ..day(table, &format!("{entity}-0115"), entity, "2026-01-15")
    })
}
