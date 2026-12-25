#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListFilter {
    pub organization_id: Option<String>,
    pub organization_alias: Option<String>,
}

impl ListFilter {
    // LiteLLM gates each filter on its truthiness, so an empty query value is no filter
    #[must_use]
    pub fn from_query(organization_id: Option<&str>, organization_alias: Option<&str>) -> Self {
        Self {
            organization_id: organization_id
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
            organization_alias: organization_alias
                .filter(|value| !value.is_empty())
                .map(str::to_owned),
        }
    }
}
