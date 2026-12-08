use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use betterlite_auth::auth_key_budgets::spend::SpendReadError;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use rust_decimal::Decimal;

pub type ShadowReadFuture = Pin<Box<dyn Future<Output = Result<Decimal, SpendReadError>> + Send>>;
pub type ShadowWriteFuture = Pin<Box<dyn Future<Output = Result<(), SpendIncrementError>> + Send>>;

pub type ShadowRead = Arc<dyn Fn(String, Decimal, Decimal) -> ShadowReadFuture + Send + Sync>;
pub type ShadowWrite = Arc<dyn Fn(String, Decimal) -> ShadowWriteFuture + Send + Sync>;

// B4083's two spend callables: read the cross-pod job counter with its fallback floor, and add a cost to it.
#[derive(Clone)]
pub struct ShadowSpend {
    pub read_spend: ShadowRead,
    pub write_spend: ShadowWrite,
}
