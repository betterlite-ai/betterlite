use crate::team_fields::validation::TeamMetadataSchemaRegistry;
use crate::team_request_contracts::metadata::TeamMetadataSchemaResponse;

// team_endpoints.py get_team_metadata_schema: the configured fields, empty when no schema is declared
#[must_use]
pub fn metadata_schema(registry: &TeamMetadataSchemaRegistry) -> TeamMetadataSchemaResponse {
    TeamMetadataSchemaResponse {
        fields: registry.get(),
    }
}
