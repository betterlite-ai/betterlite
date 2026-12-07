use std::sync::Arc;

use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_file_search_loop::ports::{ResponsesFollowUp, VectorStoreSearches};
use crate::api::responses_file_search_loop::{
    ResponsesFileSearchLoop, ResponsesFileSearchLoopInput,
};

use super::GatewayCreate;
use super::RefetchTools;
use super::ResponsesMcpDispatch as Service;
use super::error::DispatchError;
use super::params::emulated_kwargs;
use super::prepare::tools_json;
use super::records::{ResponsesMcpDispatchInput, ResponsesMcpDispatchResult};

pub(super) trait FileSearchOps<CreateFailure, FollowFailure, RefetchFailure> {
    async fn file_search(
        &self,
        input: &ResponsesMcpDispatchInput,
    ) -> Result<
        ResponsesMcpDispatchResult,
        DispatchError<CreateFailure, FollowFailure, RefetchFailure>,
    >;
}

impl<Create, FollowUp, Searches, Refetch>
    FileSearchOps<Create::Error, FollowUp::Error, Refetch::Error>
    for Service<'_, Create, FollowUp, Searches, Refetch>
where
    Create: GatewayCreate,
    FollowUp: ResponsesFollowUp,
    Searches: VectorStoreSearches,
    Refetch: RefetchTools,
{
    // _responses_try_dispatch_emulated_file_search runs the emulated loop over the base create call (main.py:1084-L1122)
    async fn file_search(
        &self,
        input: &ResponsesMcpDispatchInput,
    ) -> Result<
        ResponsesMcpDispatchResult,
        DispatchError<Create::Error, FollowUp::Error, Refetch::Error>,
    > {
        let loop_input = ResponsesFileSearchLoopInput {
            input: transcode(&input.request.input)?,
            model: input.request.model.clone(),
            tools: tools_json(input.tools.as_deref())?,
            kwargs: emulated_kwargs(input),
            authorization: input.execution.search.clone(),
        };
        let caller = ResponsesFileSearchLoop {
            follow_up: self.follow_up,
            searches: self.searches,
            limits: self.limits,
            ids: Arc::clone(&self.ids),
            clock: Arc::clone(&self.clock),
        };
        let result = caller.run(&loop_input).await?;
        Ok(ResponsesMcpDispatchResult::FileSearch(Box::new(result)))
    }
}
