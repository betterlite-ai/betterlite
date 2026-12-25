import asyncio
import logging
import sys
from collections.abc import Iterator
from datetime import UTC, datetime
from typing import Final, NotRequired, TypeVar

import litellm
from litellm.litellm_core_utils.litellm_logging import Logging
from litellm.litellm_core_utils.streaming_handler import CustomStreamWrapper
from litellm.responses.mcp.chat_completions_handler import acompletion_with_mcp  # pyright: ignore[reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/responses/mcp/chat_completions_handler.py#L85-L90
from litellm.types.utils import ModelResponse, ModelResponseStream
from mcp.types import CallToolResult
from pydantic import ConfigDict, JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

from responses_mcp_discovery import (
    PROXY_MODULE,
    AllowedIds,
    Listing,
    ProxyModule,
    Recorder,
    ScriptedCache,
    patch_gateway,
    tools_of,
)
from responses_mcp_execute import Script, exchange_manager


class Input(TypedDict):
    stream: bool
    followup_stream: bool
    initial: dict[str, JsonValue]
    followup: dict[str, JsonValue]
    chunks: list[dict[str, JsonValue]]
    followup_chunks: list[dict[str, JsonValue]]
    tool_response: dict[str, JsonValue]


class MessageView(TypedDict):
    content: str | None
    provider_specific_fields: NotRequired[dict[str, JsonValue] | None]


class ChoiceView(TypedDict):
    message: MessageView


class ReplyView(TypedDict):
    choices: list[ChoiceView]


class ChunkChoice(TypedDict):
    delta: MessageView


class ChunkView(TypedDict):
    choices: list[ChunkChoice]


class Answer(TypedDict):
    messages: list[JsonValue]
    requests: list[dict[str, JsonValue]]
    effects: list[str]
    diagnostics: list[JsonValue]


JSON: Final = TypeAdapter(JsonValue)
Argument = TypeVar("Argument")


class ExecutionProxy(ProxyModule):
    proxy_logging_obj: None = None


class Execution(Script):
    def __init__(self, spec: Input, effects: list[str]) -> None:
        super().__init__({
            "tool_server_map": {}, "tool_calls": [], "response": spec["tool_response"],
            "status": None,
        })
        self.ordered_effects = effects

    @override
    async def call_tool(
        self, server_name: str, name: str, arguments: dict[str, Argument],
        *_args: Argument, **_kwargs: Argument,
    ) -> CallToolResult:
        self.ordered_effects.append("tool")
        return await super().call_tool(server_name, name, arguments)


class Stream(CustomStreamWrapper):
    steps: Iterator[dict[str, JsonValue]]
    effects: list[str]

    @override
    async def __anext__(self) -> ModelResponseStream:
        raw = next(self.steps, None)
        if raw is None:
            self.effects.append("drained")
            raise StopAsyncIteration
        return TypeAdapter(ModelResponseStream).validate_python(raw)


def scripted_stream(chunks: list[dict[str, JsonValue]], effects: list[str]) -> Stream:
    log = Logging(
        model="gpt-4o-mini", messages=None, stream=True, call_type="acompletion",
        start_time=datetime(2026, 1, 1, tzinfo=UTC), litellm_call_id="oracle",
        function_id="oracle",
    )
    wrapper = Stream(completion_stream=None, model="gpt-4o-mini", logging_obj=log)
    wrapper.steps = iter(chunks)
    wrapper.effects = effects
    return wrapper


class Completion:
    def __init__(self, spec: Input, effects: list[str]) -> None:
        self.spec = spec
        self.effects = effects
        self.started = False
        self.requests: list[dict[str, JsonValue]] = []

    async def __call__(self, **kwargs: JsonValue) -> ModelResponse | CustomStreamWrapper:
        if not self.started:
            self.started = True
            if self.spec["stream"]:
                return scripted_stream(self.spec["chunks"], self.effects)
            return TypeAdapter(ModelResponse).validate_python(self.spec["initial"])
        self.effects.append("followup")
        self.requests.append(kwargs)
        if self.spec["followup_stream"]:
            return scripted_stream(self.spec["followup_chunks"], [])
        return TypeAdapter(ModelResponse).validate_python(self.spec["followup"])


async def compute(spec: Input, completion: Completion, recorder: Recorder) -> JsonValue:
    original: list[dict[str, JsonValue]] = [{"role": "user", "content": "hi"}]
    tools: list[dict[str, JsonValue]] = [
        {"type": "mcp", "server_url": "litellm_proxy", "require_approval": "never"},
    ]
    kwargs: dict[str, JsonValue] = {"stream": spec["stream"]}
    reply = await acompletion_with_mcp("gpt-4o-mini", original, tools, **kwargs)
    messages: list[MessageView] = []
    if spec["stream"]:
        wrapper = TypeAdapter(
            CustomStreamWrapper, config=ConfigDict(arbitrary_types_allowed=True),
        ).validate_python(reply)
        async for chunk in wrapper:
            view_chunk = TypeAdapter(ChunkView).validate_json(chunk.model_dump_json())
            messages.extend(choice["delta"] for choice in view_chunk["choices"])
    else:
        response = TypeAdapter(ModelResponse).validate_python(reply)
        view = TypeAdapter(ReplyView).validate_json(response.model_dump_json())
        messages.extend(choice["message"] for choice in view["choices"])
    normalized: list[JsonValue] = []
    for message in messages:
        fields = message.get("provider_specific_fields")
        kept = {} if fields is None else dict(fields)
        kept.pop("mcp_list_tools", None)
        normalized.append({"content": message["content"], "provider_specific_fields": kept})
    diagnostics: list[JsonValue] = [
        {
            "level": "WARN" if record["level"] == "warning" else record["level"].upper(),
            "fields": {"message": record["message"].split(":", 1)[0]},
        }
        for record in recorder.messages if record["message"].startswith("Follow-up")
    ]
    answer: Answer = {
        "messages": normalized, "requests": completion.requests,
        "effects": completion.effects, "diagnostics": diagnostics,
    }
    return JSON.validate_python(answer)


def run(input_value: Input) -> JsonValue:
    effects: list[str] = []
    execution = Execution(input_value, effects)
    previous = exchange_manager(execution)
    sys.modules[PROXY_MODULE] = ExecutionProxy(ScriptedCache({}), database=False)
    listing = Listing(tools_of([{"name": "lookup", "inputSchema": {}}]))
    patch_gateway(listing, AllowedIds([]))
    recorder = Recorder()
    logger = logging.getLogger("LiteLLM")
    logger.handlers = [recorder]
    logger.setLevel(logging.DEBUG)
    completion = Completion(input_value, effects)
    litellm.acompletion = completion
    try:
        return asyncio.run(compute(input_value, completion, recorder))
    finally:
        exchange_manager(previous)
