use async_trait::async_trait;

use super::error::ScopeFailure;

// the query selectors validate_key_list_check reads, owned by the caller before the admin fallback
#[derive(Debug, Clone, Copy)]
pub struct ScopeSelectors<'query> {
    pub user_id: Option<&'query str>,
    pub team_id: Option<&'query str>,
    pub organization_id: Option<&'query str>,
    pub key_alias: Option<&'query str>,
    pub key_hash: Option<&'query str>,
}

// B781's caller scope and team collection behind the seam the composer calls
#[async_trait]
pub trait KeyListScope: Send + Sync {
    type User: Send + Sync;
    type Team: Send + Sync;

    // validate_key_list_check, returning the caller's user row when it read one
    async fn validate(
        &self,
        selectors: &ScopeSelectors<'_>,
    ) -> Result<Option<Self::User>, ScopeFailure>;

    // _fetch_user_team_objects, called once when either team flag is set
    async fn team_objects(
        &self,
        user: Option<&Self::User>,
    ) -> Result<Vec<Self::Team>, ScopeFailure>;

    // _get_member_team_ids_from_objects
    fn member_team_ids(&self, teams: &[Self::Team]) -> Vec<String>;

    // _get_admin_team_ids_from_objects
    fn admin_team_ids(&self, teams: &[Self::Team]) -> Vec<String>;

    // _get_team_ids_with_key_list_permission_from_objects
    fn list_permission_team_ids(&self, teams: &[Self::Team]) -> Vec<String>;
}

// what _apply_non_admin_alias_scope appended: its conditions and the values they bind
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AliasScopeSql {
    pub params: Vec<String>,
    pub where_parts: Vec<String>,
}

// B781's _apply_non_admin_alias_scope, given the parameters bound before it so its $n indexes stay right
#[async_trait]
pub trait AliasScope: Send + Sync {
    async fn alias_scope(&self, bound_before: &[String]) -> Result<AliasScopeSql, ScopeFailure>;
}
