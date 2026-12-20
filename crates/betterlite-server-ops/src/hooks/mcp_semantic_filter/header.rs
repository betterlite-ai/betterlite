pub(super) fn truncate_csv_at_name(csv: &str, max_length: usize) -> String {
    if csv.chars().count() <= max_length {
        return csv.to_owned();
    }
    let head: String = csv
        .chars()
        .take(max_length.saturating_add(1_usize))
        .collect();
    head.rsplit_once(',')
        .map_or_else(String::new, |(before, _after)| before.to_owned())
}
