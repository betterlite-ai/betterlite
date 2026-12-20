use betterlite_mcp::tools::schemas::OpenAiTool;
use betterlite_streaming::collected_assembly::assemble_collected;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_streaming::streamed_response_assembly::response::Response;
use futures_util::StreamExt as _;
use futures_util::stream::{BoxStream, try_unfold};
use tokio::time::timeout;

use crate::api::api_boundaries::{ApiBoundariesInput, EventBoundary, ItemsBoundary, JsonBoundary};
use crate::api::chat_mcp_plans::metadata::McpMetadata;
use crate::api::chat_mcp_plans::records::InitialCall;

use super::ChatMcpLoop;
use super::error::ChatMcpError;
use super::metadata::chunk_metadata;
use super::records::{ChatMcpLoopResult, Completion, ExecutionContext};

enum Phase {
    Initial,
    Followup,
    Done,
}

pub(super) struct LoopStream<'call> {
    service: ChatMcpLoop<'call>,
    initial: BoxStream<'call, Result<StreamChunk, ChatMcpError>>,
    followup: Option<BoxStream<'call, Result<StreamChunk, ChatMcpError>>>,
    call: &'call InitialCall,
    execution: ExecutionContext<'call>,
    metadata: McpMetadata,
    chunks: Vec<Chunk>,
    last: Option<StreamChunk>,
    phase: Phase,
    collected_bytes: usize,
    observed: usize,
    followup_started: bool,
}

impl<'call> LoopStream<'call> {
    pub(super) fn start(
        service: ChatMcpLoop<'call>,
        initial: BoxStream<'call, Result<StreamChunk, ChatMcpError>>,
        call: &'call InitialCall,
        execution: ExecutionContext<'call>,
        tools: &[OpenAiTool],
    ) -> BoxStream<'call, Result<StreamChunk, ChatMcpError>> {
        let initial_state = Self {
            service,
            initial: initial.fuse().boxed(),
            call,
            execution,
            followup: None,
            metadata: McpMetadata {
                mcp_list_tools: (!tools.is_empty()).then(|| tools.to_vec()),
                mcp_tool_calls: None,
                mcp_call_results: None,
            },
            chunks: Vec::new(),
            last: None,
            phase: Phase::Initial,
            collected_bytes: 0,
            observed: 0,
            followup_started: false,
        };
        try_unfold(initial_state, |mut state| async move {
            let item = state.next().await?;
            Ok(item.map(|chunk| (chunk, state)))
        })
        .fuse()
        .boxed()
    }

    async fn next(&mut self) -> Result<Option<StreamChunk>, ChatMcpError> {
        match self.phase {
            Phase::Initial => self.next_initial().await,
            Phase::Followup => self.next_followup().await,
            Phase::Done => Ok(None),
        }
    }

    async fn next_initial(&mut self) -> Result<Option<StreamChunk>, ChatMcpError> {
        let item = timeout(self.service.timeout, self.initial.next()).await?;
        let Some(mut chunk) = item.transpose()? else {
            self.phase = Phase::Followup;
            if let Some(mut last) = self.last.take() {
                self.finish(&mut last).await?;
                return Ok(Some(last));
            }
            return Ok(None);
        };
        self.check_chunk(&chunk)?;
        if self.chunks.is_empty() && self.metadata.mcp_list_tools.is_some() {
            chunk_metadata(&mut chunk, &self.metadata)?;
        }
        let encoded = serde_json::to_vec(&chunk)?;
        self.collected_bytes = self.collected_bytes.saturating_add(encoded.len());
        self.service
            .executor
            .limits
            .check(ApiBoundariesInput::Json(JsonBoundary {
                known_bytes: self.collected_bytes,
            }))?;
        self.chunks.push(serde_json::from_slice(&encoded)?);
        self.last = Some(chunk.clone());
        if chunk
            .choices
            .first()
            .is_some_and(|choice| choice.finish_reason.is_some())
        {
            self.phase = Phase::Followup;
            self.finish(&mut chunk).await?;
        }
        Ok(Some(chunk))
    }

    async fn finish(&mut self, chunk: &mut StreamChunk) -> Result<(), ChatMcpError> {
        let processed = self.prepare().await;
        // Even a failed continuation must let the first call finish its spend logging.
        if self.drain().await.is_err() {
            tracing::error!(
                "Error draining inner MCP stream after final chunk; spend logging may be incomplete"
            );
        }
        processed?;
        chunk_metadata(chunk, &self.metadata)?;
        Ok(())
    }

    async fn prepare(&mut self) -> Result<(), ChatMcpError> {
        let assembled =
            assemble_collected(&self.chunks, self.service.counter, (self.service.clock)())?;
        let Some(Response::Chat(response)) = assembled else {
            return Ok(());
        };
        let complete: Completion = serde_json::from_value(serde_json::to_value(response)?)?;
        self.service
            .execute(&complete, self.execution, &mut self.metadata)
            .await?;
        let Some(results) = &self.metadata.mcp_call_results else {
            return Ok(());
        };
        let request = self.service.followup(self.call, &complete, results)?;
        let reply = timeout(
            self.service.timeout,
            self.service.transport.complete(&request),
        )
        .await??;
        match reply {
            ChatMcpLoopResult::Stream(stream) => {
                self.followup = Some(stream);
                tracing::debug!("Follow-up stream created successfully");
            }
            ChatMcpLoopResult::Completion(_) | ChatMcpLoopResult::Other(_) => {
                tracing::warn!("Follow-up response is not a CustomStreamWrapper");
            }
        }
        Ok(())
    }

    async fn drain(&mut self) -> Result<(), ChatMcpError> {
        while let Some(item) = timeout(self.service.timeout, self.initial.next()).await? {
            self.check_chunk(&item?)?;
        }
        Ok(())
    }

    async fn next_followup(&mut self) -> Result<Option<StreamChunk>, ChatMcpError> {
        let Some(stream) = &mut self.followup else {
            self.phase = Phase::Done;
            if self.metadata.mcp_call_results.is_some() {
                tracing::warn!("Follow-up stream was not created despite having tool results");
            }
            return Ok(None);
        };
        if !self.followup_started {
            tracing::debug!("Follow-up stream iterator created");
            self.followup_started = true;
        }
        let item = timeout(self.service.timeout, stream.next()).await?;
        match item {
            Some(Ok(chunk)) => {
                self.check_chunk(&chunk)?;
                tracing::debug!("Follow-up chunk yielded");
                Ok(Some(chunk))
            }
            Some(Err(error)) => Err(error),
            None => {
                self.phase = Phase::Done;
                tracing::debug!("Follow-up stream exhausted");
                Ok(None)
            }
        }
    }

    fn check_chunk(&mut self, chunk: &StreamChunk) -> Result<(), ChatMcpError> {
        self.observed = self.observed.saturating_add(1);
        self.service
            .executor
            .limits
            .check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: self.observed,
            }))?;
        self.service
            .executor
            .limits
            .check(ApiBoundariesInput::Event(EventBoundary {
                known_bytes: serde_json::to_vec(chunk)?.len(),
            }))?;
        Ok(())
    }
}
