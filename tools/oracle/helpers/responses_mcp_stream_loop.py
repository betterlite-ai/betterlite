import asyncio
import logging
import sys
from collections.abc import AsyncIterator
from types import ModuleType
from typing import ClassVar, Final, NotRequired, TypeVar, cast

import litellm
from litellm.responses.mcp.litellm_proxy_mcp_handler import (
    LiteLLM_Proxy_MCP_Handler as Proxy,
)
from litellm.responses.mcp.litellm_proxy_mcp_handler import (
    MCPToolResult,
)
from litellm.responses.mcp.mcp_streaming_iterator import MCPEnhancedStreamingIterator
from litellm.responses.streaming_iterator import BaseResponsesAPIStreamingIterator as StreamBase
from litellm.types.llms.openai import ResponseCompletedEvent, ResponsesAPIStreamingResponse
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

from responses_mcp_discovery import Recorder

litellm.suppress_debug_info = True
Argument = TypeVar("Argument")
JSON: Final = TypeAdapter(JsonValue)
MAIN: Final = "litellm.responses.main"
HANDLER: Final = "litellm.responses.mcp.litellm_proxy_mcp_handler"


class Input(TypedDict):
    params: dict[str, JsonValue]
    initial: dict[str, JsonValue]
    followups: list[dict[str, JsonValue]]
    results: list[MCPToolResult]
    tool_failure: bool
    followup_failure: bool
    cancel: bool


class ItemView(TypedDict):
    type: str
    name: NotRequired[str | None]
    arguments: NotRequired[str | None]
    status: NotRequired[str | None]
    output: NotRequired[str | None]
    error: NotRequired[str | None]


class ResponseView(TypedDict):
    output: list[ItemView]


class ErrorView(TypedDict):
    type: str
    code: str
    param: str | None


class EventView(TypedDict):
    type: str
    sequence_number: NotRequired[int]
    output_index: NotRequired[int]
    delta: NotRequired[str]
    arguments: NotRequired[str]
    item: NotRequired[ItemView]
    response: NotRequired[ResponseView]
    error: NotRequired[ErrorView]


class Output(TypedDict):
    events: list[EventView]
    requests: list[dict[str, JsonValue]]
    effects: list[str]
    diagnostics: list[dict[str, str]]
    active: int


class ScriptError(Exception):
    status_code = 503


class Events:
    def __init__(self, value: dict[str, JsonValue]) -> None:
        self.events = [ResponseCompletedEvent.model_validate(value)]

    def __aiter__(self) -> AsyncIterator[ResponsesAPIStreamingResponse]:
        return self

    async def __anext__(self) -> ResponsesAPIStreamingResponse:
        if not self.events:
            raise StopAsyncIteration
        return self.events.pop(0)


def stream(value: dict[str, JsonValue]) -> StreamBase:
    events = Events(value)
    return cast(StreamBase, events)  # pyright: ignore[reportInvalidCast]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/mcp_streaming_iterator.py#L938-L942


class Script:
    def __init__(self, spec: Input) -> None:
        self.spec = spec
        self.followups = list(spec["followups"])
        self.requests: list[dict[str, JsonValue]] = []
        self.effects: list[str] = []
        self.started = asyncio.Event()
        self.active = 0

    async def execute(self) -> list[MCPToolResult]:
        self.effects.append("execute")
        self.active += 1
        self.started.set()
        try:
            if self.spec["cancel"]:
                await asyncio.Future[None]()
            if self.spec["tool_failure"]:
                raise ScriptError("tool failure")
            return self.spec["results"]
        finally:
            self.active -= 1

    async def __call__(self, *_args: Argument, **kwargs: Argument) -> StreamBase:
        self.effects.append("followup")
        self.requests.append(TypeAdapter(dict[str, JsonValue]).validate_python(kwargs))
        if self.spec["followup_failure"]:
            raise ScriptError("followup failure")
        return stream(self.followups.pop(0))


class Handler(Proxy):
    script: ClassVar[Script]

    @staticmethod
    @override
    async def _execute_tool_calls(*_args: Argument, **_kwargs: Argument) -> list[MCPToolResult]:
        return await Handler.script.execute()


class MainModule(ModuleType):
    def __init__(self, script: Script) -> None:
        super().__init__(MAIN)
        self.aresponses = script


class HandlerModule(ModuleType):
    def __init__(self, script: Script) -> None:
        super().__init__(HANDLER)
        Handler.script = script
        self.LiteLLM_Proxy_MCP_Handler = Handler


async def drive(iterator: MCPEnhancedStreamingIterator) -> list[EventView]:
    events: list[EventView] = []
    while True:
        try:
            event = await iterator.__anext__()
        except StopAsyncIteration:
            return events
        events.append(TypeAdapter(EventView).validate_json(event.model_dump_json()))


async def compute(spec: Input, script: Script) -> list[EventView]:
    iterator = MCPEnhancedStreamingIterator(
        base_iterator=stream(spec["initial"]), mcp_events=[],
        tool_server_map={"weather": "server"},
        mcp_tools_with_litellm_proxy=[{"require_approval": "never"}],
        original_request_params=spec["params"],
    )
    if not spec["cancel"]:
        return await drive(iterator)
    task = asyncio.create_task(drive(iterator))
    await script.started.wait()
    task.cancel()
    try:
        return await task
    except asyncio.CancelledError:
        return []


def run(spec: Input) -> JsonValue:
    script = Script(spec)
    recorder = Recorder()
    logger = logging.getLogger("LiteLLM")
    saved_handlers, saved_level = logger.handlers, logger.level
    old_main, old_handler = sys.modules[MAIN], sys.modules[HANDLER]
    logger.handlers = [recorder]
    logger.setLevel(logging.DEBUG)
    sys.modules[MAIN], sys.modules[HANDLER] = MainModule(script), HandlerModule(script)
    try:
        events = asyncio.run(compute(spec, script))
    finally:
        sys.modules[MAIN], sys.modules[HANDLER] = old_main, old_handler
        logger.handlers = saved_handlers
        logger.setLevel(saved_level)
    diagnostics = [
        {"level": entry["level"], "message": entry["message"].split(":", 1)[0]}
        for entry in recorder.messages
        if entry["message"].startswith((
            "Error in tool execution", "Error creating follow-up iterator", "MCP auto-execute hit",
        ))
    ]
    output: Output = {
        "events": events, "requests": script.requests, "effects": script.effects,
        "diagnostics": diagnostics, "active": script.active,
    }
    return JSON.validate_python(output)
