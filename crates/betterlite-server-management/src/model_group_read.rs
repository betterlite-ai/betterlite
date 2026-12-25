pub mod info;
pub mod list;

mod tests;

// Both read handlers check this before their try, where LiteLLM tests prisma_client itself.
pub(crate) const DATABASE_NOT_CONNECTED: &str = "Database not connected.";
