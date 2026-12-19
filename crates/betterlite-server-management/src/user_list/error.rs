use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::table_ops::rows::RowError;

#[derive(Debug, thiserror::Error)]
pub enum UserListError {
    #[error("No db connected. prisma client=None")]
    NoDatabase,
    #[error("Only proxy admins and organization admins can list users.")]
    Forbidden,
    #[error("You do not have org_admin access to the requested organization(s).")]
    Organization,
    #[error(
        "Invalid sort column. Must be one of: user_id, user_email, created_at, spend, user_alias, user_role"
    )]
    SortColumn,
    #[error("Invalid sort order. Must be 'asc' or 'desc'")]
    SortOrder,
    #[error("invalid pagination arithmetic")]
    Pagination,
    #[error("user lookup failed")]
    Lookup(#[from] UserLookupError),
    #[error("user list query failed")]
    Database(#[from] DbError),
    #[error("user row is invalid")]
    Row(#[from] RowError),
}

impl UserListError {
    #[must_use]
    pub const fn http_status(&self) -> Option<u16> {
        match self {
            Self::NoDatabase => Some(500),
            Self::Forbidden | Self::Organization => Some(403),
            Self::SortColumn | Self::SortOrder => Some(400),
            Self::Lookup(_) | Self::Database(_) | Self::Row(_) | Self::Pagination => None,
        }
    }
}
