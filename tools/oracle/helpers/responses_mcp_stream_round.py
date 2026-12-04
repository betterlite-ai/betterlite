import asyncio
import logging
from collections.abc import Sequence
from typing import Final, NotRequired, TypedDict, cast

import litellm
from litellm.responses.mcp.litellm_proxy_mcp_handler import LiteLLM_Proxy_MCP_Handler as Proxy
from litellm.responses.mcp.litellm_proxy_mcp_handler import MCPToolResult
from litellm.responses.mcp.mcp_streaming_iterator import MCPEnhancedStreamingIterator
from litellm.responses.streaming_iterator import BaseResponsesAPIStreamingIterator as StreamBase
from litellm.types.llms.openai import (
    GenericEvent,
    OutputItemAddedEvent,
    ResponseCompletedEvent,
    ResponseCreatedEvent,
    ResponseInProgressEvent,
    ResponsesAPIStreamingResponse,
)
from pydantic import BaseModel, JsonValue, TypeAdapter, ValidationError
from typing_extensions import override

litellm.suppress_debug_info = True

JSON: Final = TypeAdapter(JsonValue)
VIEW: Final = TypeAdapter(dict[str, JsonValue])


class FailureSpec(TypedDict):
    status_code: int | None
    message: str


class AdvanceSpec(TypedDict):
    results: NotRequired[list[dict[str, JsonValue]]]
    pending: NotRequired[list[dict[str, JsonValue]]]
    follow_up_events: NotRequired[list[dict[str, JsonValue]] | None]
    failure: NotRequired[FailureSpec]


class ScenarioSpec(TypedDict):
    params: NotRequired[dict[str, JsonValue] | None]
    mcp_tools: NotRequired[list[dict[str, JsonValue]]]
    base_events: NotRequired[list[dict[str, JsonValue]] | None]
    discovery: NotRequired[list[dict[str, JsonValue]]]
    advances: NotRequired[list[AdvanceSpec]]
    last_sequence_number: NotRequired[int]
    emit_error_frame: NotRequired[bool]
    frame_error: NotRequired[FailureSpec]


class CaseInput(TypedDict):
    operation: str
    scenarios: list[ScenarioSpec]


class _ScriptedError(Exception):
    def __init__(self, status_code: int | None, message: str) -> None:
        super().__init__(message)
        self.status_code = status_code


class _ScriptedStream:
    def __init__(self, values: list[dict[str, JsonValue]]) -> None:
        self.events: list[ResponsesAPIStreamingResponse] = [_event(value) for value in values]

    def __aiter__(self) -> "_ScriptedStream":
        return self

    async def __anext__(self) -> ResponsesAPIStreamingResponse:
        if len(self.events) == 0:
            raise StopAsyncIteration
        return self.events.pop(0)


class _Diagnostics(logging.Handler):
    def __init__(self) -> None:
        super().__init__(level=logging.DEBUG)
        self.records: list[dict[str, JsonValue]] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        message = record.getMessage()
        if message.startswith(("Cached response ID: ", "Updating response ID from ")):
            self.records.append({"level": record.levelname.lower(), "message": message})


EVENT_MODELS: Final[dict[str, type[BaseModel]]] = {
    "response.created": ResponseCreatedEvent,
    "response.in_progress": ResponseInProgressEvent,
    "response.completed": ResponseCompletedEvent,
    "response.output_item.added": OutputItemAddedEvent,
}


def _event(value: dict[str, JsonValue]) -> ResponsesAPIStreamingResponse:
    selected = EVENT_MODELS.get(str(value.get("type")))
    model = GenericEvent if selected is None else selected
    try:
        event = model.model_validate(value)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/transformation.py#L646
    except ValidationError:
        event = model.model_construct(None, **value)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/transformation.py#L653
    return cast(ResponsesAPIStreamingResponse, event)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/types/llms/openai.py#L1889


def _project(item: BaseModel | dict[str, JsonValue]) -> dict[str, JsonValue]:
    fields: dict[str, JsonValue] = {}
    match item:
        case BaseModel():  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/litellm_core_utils/health_check_helpers.py#L277-L287
            fields = VIEW.validate_json(item.model_dump_json())
        case dict():
            fields = VIEW.validate_python(item)
    return {"type": fields.get("type"), "id": fields.get("id"), "call_id": fields.get("call_id")}


class _Round(MCPEnhancedStreamingIterator):
    advances: list[AdvanceSpec] = []  # noqa: RUF012  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L264
    actions: list[dict[str, JsonValue]] = []  # noqa: RUF012  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L264
    failure: _ScriptedError | None = None
    follow_up: StreamBase | None = None

    @override
    async def _create_initial_response_iterator(  # ast-grep-ignore: no-long-names  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L687
        self,
    ) -> None:
        missing = _ScriptedError(None, "the helper always supplies the base iterator")
        self._initial_creation_error = missing
        self._stream_error = missing

    @override
    async def _generate_tool_execution_events(  # ast-grep-ignore: no-long-names  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L731
        self,
    ) -> None:
        if self.collected_response is None:
            return
        tool_calls = Proxy._extract_tool_calls_from_response(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L566
            self.collected_response
        )
        if len(tool_calls) == 0:
            return
        advance = self.advances.pop(0)
        self.actions.append({"kind": "execute_tools", "response_id": self.collected_response.id})
        results = advance.get("results")
        self.tool_results = [] if results is None else cast(Sequence[MCPToolResult], results)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/litellm_proxy_mcp_handler.py#L871
        self._tool_results_for_response = self.collected_response
        pending = advance.get("pending")
        self._pending_mcp_call_items = (
            [] if pending is None else cast("list[dict[str, object]]", pending)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L868
        )
        failure = advance.get("failure")
        if failure is not None:
            self.failure = _ScriptedError(failure["status_code"], failure["message"])
        following = advance.get("follow_up_events")
        self.follow_up = (
            None
            if following is None
            else cast(StreamBase, _ScriptedStream(following))  # pyright: ignore[reportInvalidCast]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/streaming_iterator.py#L291
        )

    @override
    async def _create_follow_up_iterator(self) -> None:
        if (
            self.collected_response is None
            or self.collected_response is not self._tool_results_for_response
        ):
            self.base_iterator = None
            return
        self.base_iterator = self.follow_up
        self.follow_up = None
        if self.base_iterator is None:
            self._stream_error = self.failure
            return
        self.collected_response = None
        self._cached_response_id = None
        self._round_index += 1

    def snapshot(self) -> dict[str, JsonValue]:
        composed = [
            _project(cast("BaseModel | dict[str, JsonValue]", item))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L344
            for item in self._composed_output
        ]
        pending = [
            _project(cast("dict[str, JsonValue]", item))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L344
            for item in self._pending_mcp_call_items
        ]
        error = cast(_ScriptedError | None, self._stream_error)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L344
        stream_error: JsonValue = None
        if error is not None:
            stream_error = JSON.validate_python({  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L419
                "status_code": error.status_code,
                "message": str(error),
            })
        headers = JSON.validate_python(
            {  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L344
                "mcp_auth_header": self.mcp_auth_header,
                "mcp_server_auth_headers": self.mcp_server_auth_headers,
                "oauth2_headers": self.oauth2_headers,
                "raw_headers": self.raw_headers,
            }
        )
        return {
            "phase": self.phase,
            "finished": self.finished,
            "is_async": self.is_async,
            "model": self.model,
            "headers": headers,
            "should_auto_execute": self.should_auto_execute,
            "cached_response_id": self._cached_response_id,
            "initial_creation_error": self._initial_creation_error is not None,
            "stream_error": stream_error,
            "error_event_emitted": self._error_event_emitted,
            "last_sequence_number": self._last_sequence_number,
            "round_index": self._round_index,  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L344
            "output_index_offset": self._output_index_offset,
            "round_max_output_index": self._round_max_output_index,
            "composed_output": JSON.validate_python(composed),
            "pending_mcp_call_items": JSON.validate_python(pending),
            "collected_response_id": (
                None if self.collected_response is None else self.collected_response.id
            ),
            "mcp_discovery_len": len(self.mcp_discovery_events),
            "tool_execution_len": len(self.tool_execution_events),
            "follow_up_pending": self._follow_up_pending(),
        }


def _round(scenario: ScenarioSpec, events: list[JsonValue]) -> _Round:
    discovery = scenario.get("discovery")
    base_events = scenario.get("base_events")
    advances = scenario.get("advances")
    iterator = _Round(
        base_iterator=(
            None
            if base_events is None
            else cast(StreamBase, _ScriptedStream(base_events))  # pyright: ignore[reportInvalidCast]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/streaming_iterator.py#L291
        ),
        mcp_events=[] if discovery is None else [_event(item) for item in discovery],
        tool_server_map={},
        mcp_tools_with_litellm_proxy=scenario.get("mcp_tools"),
        user_api_key_auth=None,
        original_request_params=scenario.get("params"),
    )
    iterator.advances = [] if advances is None else list(advances)
    iterator.actions = []
    iterator.tool_results = []
    if scenario.get("emit_error_frame") is True:
        last = scenario.get("last_sequence_number")
        iterator._last_sequence_number = (  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L436
            0 if last is None else last
        )
        frame = scenario.get("frame_error")
        iterator._stream_error = (  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L419
            None if frame is None else _ScriptedError(frame["status_code"], frame["message"])
        )
        event = iterator._make_stream_error_event()  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L419
        events.append(JSON.validate_json(event.model_dump_json()))
    return iterator


async def _drive(iterator: _Round, events: list[JsonValue]) -> None:
    while True:
        try:
            event = await iterator.__anext__()
        except StopAsyncIteration:
            iterator.actions.append({"kind": "finished"})
            return
        events.append(JSON.validate_json(event.model_dump_json()))


def _scenario_view(operation: str, scenario: ScenarioSpec) -> dict[str, JsonValue]:
    events: list[JsonValue] = []
    iterator = _round(scenario, events)
    diagnostics = _Diagnostics()
    logger = logging.getLogger("LiteLLM")
    previous_handlers = logger.handlers
    previous_level = logger.level
    logger.handlers = [diagnostics]
    logger.setLevel(logging.DEBUG)
    frame_only = scenario.get("emit_error_frame") is True
    try:
        if not frame_only and operation != "constructor_defaults_and_headers":
            asyncio.run(_drive(iterator, events))
    finally:
        logger.handlers = previous_handlers
        logger.setLevel(previous_level)
    return {
        "events": JSON.validate_python(events),
        "actions": JSON.validate_python(iterator.actions),
        "state": JSON.validate_python(iterator.snapshot()),
        "diagnostics": JSON.validate_python(diagnostics.records),
    }


def run(value: CaseInput) -> JsonValue:
    views = [_scenario_view(value["operation"], item) for item in value["scenarios"]]
    return JSON.validate_python(views)
