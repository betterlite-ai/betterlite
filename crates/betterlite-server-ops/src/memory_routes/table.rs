use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::TableError;

use crate::memory_records::filter::MemoryWhere;
use crate::memory_records::models::MemoryRow;
use crate::memory_records::store::MemoryRows;

// create_memory's create_data: the scope it resolved, and the caller as created_by and updated_by
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMemory {
    pub key: String,
    pub value: String,
    // JSON text for the Json? column; None leaves the column SQL NULL
    pub metadata: Option<String>,
    pub user_id: Option<String>,
    pub team_id: Option<String>,
    pub author: Option<String>,
}

// upsert_memory's update data: a column the body did not send keeps its stored value
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryChanges {
    pub value: Option<String>,
    // JSON text, where an explicit null in the body is the literal null
    pub metadata: Option<String>,
    pub updated_by: Option<String>,
}

// find_many's skip and take, newest updated_at first
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryPage {
    pub skip: i64,
    pub take: i64,
}

// memory_endpoints.py _memory_table: the LiteLLM_MemoryTable calls the routes make beyond the scoped lookup
#[async_trait]
pub trait MemoryTable: MemoryRows {
    async fn create(&self, row: &NewMemory) -> Result<MemoryRow, TableError>;

    async fn count(&self, filter: Option<&MemoryWhere>) -> Result<i64, TableError>;

    async fn find_page(
        &self,
        filter: Option<&MemoryWhere>,
        page: MemoryPage,
    ) -> Result<Vec<MemoryRow>, TableError>;

    // Prisma's update and delete answer None when no row has the memory_id
    async fn update(
        &self,
        memory_id: &str,
        changes: &MemoryChanges,
    ) -> Result<Option<MemoryRow>, TableError>;

    async fn delete(&self, memory_id: &str) -> Result<Option<MemoryRow>, TableError>;
}
