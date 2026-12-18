use betterlite_models::judge_primitives::provider_qualified::ProviderCache;
use betterlite_models::resolution::ResolutionContext;

use crate::judge_targets::router::JudgeRouter;
use crate::judge_targets::sdk::JudgeSdk;

pub struct JudgeResolver<'resolve> {
    pub router: Option<&'resolve dyn JudgeRouter>,
    pub cache: &'resolve ProviderCache,
    pub context: &'resolve ResolutionContext<'resolve>,
}

pub struct JudgeDispatcher<'dispatch> {
    pub resolver: JudgeResolver<'dispatch>,
    pub sdk: &'dispatch dyn JudgeSdk,
}
