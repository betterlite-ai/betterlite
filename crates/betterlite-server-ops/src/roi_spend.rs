use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::spend::read_spend;
use betterlite_roi::records::ROISpendRecord;
use chrono::NaiveDate;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub trait SpendReader {
    fn read(
        &self,
        start: NaiveDate,
        end: NaiveDate,
    ) -> impl Future<Output = Result<Vec<ROISpendRecord>, DbError>> + Send;
}

pub type SpendFuture<'read> =
    Pin<Box<dyn Future<Output = Result<Vec<ROISpendRecord>, DbError>> + Send + 'read>>;

pub trait SpendReads: Send + Sync {
    fn read_spend(&self, start: NaiveDate, end: NaiveDate) -> SpendFuture<'_>;
}

pub struct PostgresSpendReader {
    pub store: PostgresStore,
}

impl SpendReader for PostgresSpendReader {
    async fn read(&self, start: NaiveDate, end: NaiveDate) -> Result<Vec<ROISpendRecord>, DbError> {
        let client = self.store.session().await?;
        read_spend(&**client, start, end).await
    }
}

impl SpendReads for PostgresSpendReader {
    fn read_spend(&self, start: NaiveDate, end: NaiveDate) -> SpendFuture<'_> {
        Box::pin(SpendReader::read(self, start, end))
    }
}

impl SpendReader for Arc<dyn SpendReads> {
    fn read(
        &self,
        start: NaiveDate,
        end: NaiveDate,
    ) -> impl Future<Output = Result<Vec<ROISpendRecord>, DbError>> + Send {
        self.read_spend(start, end)
    }
}

mod tests;
