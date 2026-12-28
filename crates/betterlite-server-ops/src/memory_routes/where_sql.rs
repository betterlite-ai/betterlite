use crate::memory_records::filter::{KeyMatch, MemoryWhere};

// Prisma's where tree as SQL: every value becomes the next numbered text parameter, never part of the SQL text
pub(super) fn render(filter: &MemoryWhere, params: &mut Vec<String>) -> String {
    match filter {
        MemoryWhere::UserId { user_id } => equals("user_id", user_id, params),
        MemoryWhere::TeamId { team_id } => equals("team_id", team_id, params),
        MemoryWhere::MemoryId { memory_id } => equals("memory_id", memory_id, params),
        MemoryWhere::Key {
            key: KeyMatch::Exact(key),
        } => equals("key", key, params),
        MemoryWhere::Key {
            key: KeyMatch::StartsWith { starts_with },
        } => {
            params.push(starts_with.clone());
            // starts_with compares the text as given, where a LIKE pattern would read % and _ as wildcards
            format!("starts_with(\"key\", ${})", params.len())
        }
        MemoryWhere::AnyOf { any_of } => group(any_of, " OR ", "FALSE", params),
        MemoryWhere::AllOf { all_of } => group(all_of, " AND ", "TRUE", params),
    }
}

fn equals(column: &str, value: &str, params: &mut Vec<String>) -> String {
    params.push(value.to_owned());
    format!("\"{column}\" = ${}", params.len())
}

// Prisma matches nothing for an empty OR and everything for an empty AND
fn group(parts: &[MemoryWhere], joiner: &str, empty: &str, params: &mut Vec<String>) -> String {
    if parts.is_empty() {
        return empty.to_owned();
    }
    let mut rendered = Vec::with_capacity(parts.len());
    for part in parts {
        rendered.push(render(part, params));
    }
    format!("({})", rendered.join(joiner))
}
