use betterlite_auth::source_auth::source_identity;

use super::SourceGrant;
mod tests;

#[must_use]
pub fn attributing_source<'grants>(
    grants: &'grants [SourceGrant],
    server_id: &str,
) -> Option<&'grants SourceGrant> {
    let mut chosen: Option<(&str, &SourceGrant)> = None;
    for grant in grants
        .iter()
        .filter(|grant| grant.servers.contains(server_id))
    {
        let team_id = source_identity(&grant.source).team_id?;
        if chosen.is_none_or(|(current, _)| team_id < current) {
            chosen = Some((team_id, grant));
        }
    }
    chosen.map(|(_, grant)| grant)
}
