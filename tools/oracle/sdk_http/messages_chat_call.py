import asyncio
import json
import re
from collections.abc import AsyncIterator, Coroutine, Iterator
from typing import Final, Literal, Protocol, TypeAlias, TypedDict, cast

import litellm
import openai
from litellm.llms.anthropic.pass_through.adapters.handler import (
    LiteLLMMessagesToCompletionTransformationHandler as Handler,
)
from litellm.llms.anthropic.pass_through.context_management import errors
from litellm.llms.anthropic.pass_through.context_management.editors import compact
from litellm.types.llms.anthropic_messages.anthropic_response import (
    AnthropicMessagesResponse,
)
from pydantic import BaseModel, ConfigDict, Field, JsonValue, TypeAdapter

from messages_context_preparation import (
    REAL_COUNTER,
    Deployment,
    ScriptedCounter,
    Setting,
)
from messages_sync_stream import NORMALIZED_ID
from openai_chat import project_failure

ANTHROPIC_ERROR: Final = "AnthropicContextManagementError"
MESSAGE_ID: Final = re.compile(
    r"msg_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"
)
SHAPE: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])
EVENT: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
SUMMARY_MAX_TOKENS: Final = 4096
EVENT_PREFIX: Final = "event: "
DATA_PREFIX: Final = "data: "
# a frame carries one event line and one data line
FRAME_LINES: Final = 2

# The handler answers a message or a sync iterator directly; the async mode answers a coroutine resolving to either
Answer: TypeAlias = AnthropicMessagesResponse | Iterator[bytes] | AsyncIterator[bytes]
Work: TypeAlias = (
    Answer
    | Coroutine[
        None, None, AnthropicMessagesResponse | AsyncIterator[bytes] | Iterator[bytes]
    ]
)
# What a case sends beside the declared arguments: JSON, or the router standing in for the proxy's
Argument: TypeAlias = JsonValue | Deployment


class HandlerEntry(Protocol):
    def anthropic_messages_handler(self, **kwargs: Argument) -> Work: ...


ENTRY: Final[HandlerEntry] = cast(HandlerEntry, Handler)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/anthropic/pass_through/adapters/handler.py#L692-L714


class Request(BaseModel):
    model_config = ConfigDict(extra="forbid")

    max_tokens: int
    messages: list[dict[str, JsonValue]]
    model: str
    system: str | list[dict[str, JsonValue]] | None = None
    temperature: float | None = None
    tools: list[JsonValue] | None = None
    stream: bool | None = None


class Run(BaseModel):
    model_config = ConfigDict(extra="forbid")

    is_async: bool = False
    summary_model: str | None = None
    extras: dict[str, JsonValue] = Field(default_factory=dict)
    context_management: dict[str, JsonValue] | list[JsonValue] | None = None
    counter: int = 50_001
    request: Request


class Call(BaseModel):
    model_config = ConfigDict(extra="forbid")

    runs: list[Run]


class StreamView(TypedDict):
    frames: list[str]
    events: list[JsonValue]


class RunOutcome(TypedDict):
    is_async: bool
    response: JsonValue
    stream: StreamView | None
    failure: dict[str, JsonValue] | None


class Value(TypedDict):
    runs: list[RunOutcome]


class Outcome(TypedDict):
    messages_chat_call: dict[Literal["value"], Value]


class UnexpectedAnswerError(ValueError):
    def __init__(self) -> None:
        super().__init__("the handler answered outside the message and stream results")


# The summary settings the editors read are process globals, so each run sets and restores them
def patch_settings(run: Run) -> None:
    object.__setattr__(compact, "_read_summary_model_setting", Setting(run.summary_model))
    object.__setattr__(compact, "_read_summary_max_tokens_setting", Setting(SUMMARY_MAX_TOKENS))


def invoke(run: Run, api_base: str) -> Work:
    request = run.request
    arguments: dict[str, Argument] = {
        **run.extras,
        "api_key": "sk-test",
        "api_base": api_base,
        "num_retries": 0,
        "_is_async": run.is_async,
        "max_tokens": request.max_tokens,
        "messages": request.messages,
        "model": request.model,
        "system": request.system,
        "temperature": request.temperature,
        "tools": request.tools,
        "stream": request.stream,
    }
    if run.context_management is not None:
        arguments["context_management"] = run.context_management
    if run.summary_model is not None:
        arguments["litellm_router"] = Deployment(api_base)
    return ENTRY.anthropic_messages_handler(**arguments)


def context_failure(error: errors.AnthropicContextManagementError) -> dict[str, JsonValue]:
    fields: dict[str, JsonValue] = {
        "class": ANTHROPIC_ERROR,
        "status": error.status_code,
        "message": error.message,
    }
    return SHAPE.validate_python(fields)


def provider_failure(error: openai.APIError) -> dict[str, JsonValue]:
    projected = project_failure(error)
    if projected.failure is None:
        raise UnexpectedAnswerError
    return SHAPE.validate_json(projected.failure.model_dump_json(by_alias=True))


def answered(run: Run, value: AnthropicMessagesResponse) -> RunOutcome:
    return RunOutcome(
        is_async=run.is_async,
        response=SHAPE.validate_json(json.dumps(value)),
        stream=None,
        failure=None,
    )


def event(frame: str) -> JsonValue:
    lines = frame.splitlines()
    if len(lines) < FRAME_LINES:
        raise UnexpectedAnswerError
    name = lines[0].removeprefix(EVENT_PREFIX)
    data = lines[1].removeprefix(DATA_PREFIX)
    if name == lines[0] or data == lines[1]:
        raise UnexpectedAnswerError
    return {"event": name, "data": EVENT.validate_json(data)}


def streamed(run: Run, frames: list[bytes]) -> RunOutcome:
    written = [MESSAGE_ID.sub(NORMALIZED_ID, frame.decode()) for frame in frames]
    return RunOutcome(
        is_async=run.is_async,
        response=None,
        stream=StreamView(frames=written, events=[event(frame) for frame in written]),
        failure=None,
    )


async def collect_async(frames: AsyncIterator[bytes]) -> list[bytes]:
    collected: list[bytes] = []
    async for frame in frames:
        collected.append(frame)
    return collected


def answered_sync(run: Run, work: Work) -> RunOutcome:
    match work:
        case Coroutine():
            raise UnexpectedAnswerError
        case Iterator():
            return streamed(run, list(work))
        case AsyncIterator():
            raise UnexpectedAnswerError
        case object():
            return answered(run, work)


async def answered_after_await(
    run: Run,
    value: AnthropicMessagesResponse | AsyncIterator[bytes] | Iterator[bytes],
) -> RunOutcome:
    match value:
        case AsyncIterator():
            return streamed(run, await collect_async(value))
        case Iterator():
            raise UnexpectedAnswerError
        case object():
            return answered(run, value)


async def answered_async(run: Run, work: Work) -> RunOutcome:
    match work:
        case Coroutine():
            return await answered_after_await(run, await work)
        case object():
            raise UnexpectedAnswerError


def run_one(run: Run, api_base: str) -> RunOutcome:
    patch_settings(run)
    object.__setattr__(litellm, "token_counter", ScriptedCounter(run.counter))
    try:
        work = invoke(run, api_base)
        if run.is_async:
            return asyncio.run(answered_async(run, work))
        return answered_sync(run, work)
    except errors.AnthropicContextManagementError as error:
        return RunOutcome(
            is_async=run.is_async,
            response=None,
            stream=None,
            failure=context_failure(error),
        )
    except openai.APIError as error:
        return RunOutcome(
            is_async=run.is_async,
            response=None,
            stream=None,
            failure=provider_failure(error),
        )
    finally:
        object.__setattr__(litellm, "token_counter", REAL_COUNTER)


class MessagesChatCallRequest(BaseModel):
    model_config = ConfigDict(extra="forbid")

    messages_chat_call: Call

    def serialize(self, api_base: str) -> str:
        runs = [run_one(run, api_base) for run in self.messages_chat_call.runs]
        outcome: Outcome = {"messages_chat_call": {"value": {"runs": runs}}}
        return TypeAdapter(Outcome).dump_json(outcome).decode()
