import asyncio
import importlib
import json
import logging
from collections.abc import AsyncIterator, Awaitable, Iterator
from contextlib import aclosing
from http import HTTPStatus
from typing import Final, NamedTuple, Protocol, TypeVar

import httpx
import pytest
from completion_server import (
    GOOD_KEY,
    OPENAI,
    STREAM_PARTS,
    LiteLLMSync,
    stream_payload,
    stream_response,
)
from messages_server import BAD_KEY, METADATA, RESPONSE, STREAM_BYTES, MessagesServer
from pydantic import BaseModel, JsonValue, ValidationError
from test_completion import (
    STREAM_MODEL,
    STREAM_OPTIONS,
    SerializedChunk,
    check_stream_mock,
    mock_sequences,
    stream_mock,
)
from test_native_router_call import RouterServer, deployment, prepare_env, router_for
from typing_extensions import Unpack, override

from betterlite import Router
from betterlite._completion.arguments import JSON_OBJECT, CallValue
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._native import NativeError
from betterlite._router.calls import (
    ChatSource,
    MessagesSource,
    MessagesStream,
    RouterCalls,
    RouterStream,
    request_text,
)
from betterlite.exceptions import (
    AuthenticationError,
    BadRequestError,
    InternalServerError,
    RateLimitError,
)
from betterlite.main import acompletion, completion
from betterlite.types.utils import Message, ModelResponse, ModelResponseStream, Usage
from betterlite.types.utils.base import DumpOptions

CHAT: Final = "backup-group"
CLAUDE: Final = "claude-group"
PROMPT: Final[list[dict[str, JsonValue] | Message]] = [{"role": "user", "content": "Hi"}]
FAIL: Final[list[dict[str, JsonValue] | Message]] = [{"role": "user", "content": "fail"}]
FASTEST: Final = "fastest_response_batch_completion"
RETRIES: Final = 2
LIMIT: Final = 5
Chunk = TypeVar("Chunk", ModelResponseStream, bytes)


class Live(NamedTuple):
    router: RouterCalls
    chat_url: str
    messages: MessagesServer


@pytest.fixture(autouse=False)
def live(monkeypatch: pytest.MonkeyPatch) -> Iterator[Live]:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        yield Live(RouterCalls(router_for(chat, messages)), chat.url, messages)


def hidden(
    response: ModelResponse | SerializedChunk | RouterStream | MessagesStream,
    field: str | None,
) -> JsonValue:
    params = response._hidden_params  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/router.py#L4371
    if field is None:
        return params
    assert field in params
    return params[field]


def reply(answer: ModelResponse | RouterStream | Exception) -> ModelResponse:
    match answer:
        case ModelResponse():
            return answer
        case RouterStream() | Exception():
            raise AssertionError(f"expected a chat response, got {answer!r}")


def stream_of(answer: ModelResponse | RouterStream) -> RouterStream:
    match answer:
        case RouterStream():
            return answer
        case ModelResponse():
            raise AssertionError("expected streaming chat")


async def call_both(router: RouterCalls) -> tuple[ModelResponse, ModelResponse]:
    sync = router.completion(CHAT, [Message(role="user", content="sync")])
    asynchronous = await router.acompletion(CHAT, PROMPT, priority=0)
    return reply(sync), reply(asynchronous)


def test_calls_in_running_loop(live: Live) -> None:
    sync, asynchronous = asyncio.run(call_both(live.router))
    assert sync.choices[0].message.content == "sync"
    assert asynchronous.choices[0].message.content == "Hi"
    assert hidden(sync, "model_id") == "east"
    assert hidden(asynchronous, "api_base") == live.chat_url
    headers = JSON_OBJECT.validate_python(hidden(asynchronous, "additional_headers"))
    assert headers["x-litellm-request-prioritization-used"] is True
    assert "_hidden_params" not in asynchronous.model_dump()


def test_calls_kwargs(live: Live, caplog: pytest.LogCaptureFixture) -> None:
    with caplog.at_level(logging.WARNING, logger="LiteLLM"):
        result = live.router.completion(CHAT, PROMPT, logger_fn=print, timeout="10", client=None)
    assert reply(result).choices[0].message.content == "Hi"
    assert "logger_fn is not called" in caplog.text
    with pytest.raises(UnsupportedCallArgument, match="client"):
        live.router.completion(CHAT, PROMPT, client=live.messages)
    with pytest.raises(UnsupportedCallArgument, match="shared_session"):
        asyncio.run(live.router.acompletion(CHAT, PROMPT, shared_session=live.messages))
    with pytest.raises(ValidationError):
        live.router.completion(CHAT, PROMPT, unsupported=print)
    with pytest.raises(InternalServerError, match="mock failure"):
        asyncio.run(live.router.acompletion(CHAT, PROMPT, mock_response=ValueError("mock failure")))


class Answer(BaseModel):
    text: str


def test_calls_json_arguments() -> None:
    mock = ModelResponse(model=CHAT)
    values: dict[str, CallValue] = {
        "timeout": httpx.Timeout(10, connect=1),
        "response_format": Answer,
        "mock_response": mock,
        "metadata": METADATA,
        "priority": 0,
        "stream": False,
        "user": None,
        "litellm_logging_obj": print,
        "acompletion": True,
    }
    request = JSON_OBJECT.validate_json(request_text(CHAT, [], values))
    assert request["timeout"] == {"connect": 1, "read": 10, "write": 10, "pool": 10}
    assert request["mock_response"] == mock.model_dump(exclude_none=True)
    response_format = JSON_OBJECT.validate_python(request["response_format"])
    assert response_format["type"] == "json_schema"
    assert request["metadata"] == METADATA
    assert request["priority"] == 0
    assert request["stream"] is False
    assert "user" not in request
    assert "litellm_logging_obj" not in request
    assert "acompletion" not in request


def check_chunks(chunks: list[ModelResponseStream]) -> None:
    deltas = [choice.delta for chunk in chunks for choice in chunk.choices]
    assert deltas[0].role == "assistant"
    assert [delta.content for delta in deltas if delta.content] == list(STREAM_PARTS)
    assert all(chunk.object == "chat.completion.chunk" for chunk in chunks)


def test_streams_blocking(live: Live) -> None:
    stream = stream_of(live.router.completion(CHAT, PROMPT, stream=True))
    assert hidden(stream, "model_id") == "east"
    check_chunks(list(stream))
    assert next(stream, None) is None
    stream.close()


async def drain(stream: AsyncIterator[Chunk]) -> list[Chunk]:
    chunks = [chunk async for chunk in stream]
    assert await anext(stream, None) is None
    return chunks


async def collect_chat(
    call: Awaitable[ModelResponse | RouterStream], field: str
) -> tuple[list[ModelResponseStream], JsonValue]:
    async with aclosing(stream_of(await call)) as stream:
        return await drain(stream), hidden(stream, field)


def test_streams_async(live: Live) -> None:
    chunks, model_id = asyncio.run(
        collect_chat(live.router.acompletion(CHAT, PROMPT, stream=True), "model_id")
    )
    assert model_id == "east"
    check_chunks(chunks)


class ReferenceRouter(Protocol):
    def completion(self, **kwargs: CallValue) -> Iterator[SerializedChunk]: ...
    async def acompletion(self, **kwargs: CallValue) -> AsyncIterator[SerializedChunk]: ...


class RouterFactory(Protocol):
    def __call__(
        self, *, model_list: list[dict[str, JsonValue]],
        default_litellm_params: dict[str, CallValue], num_retries: int,
    ) -> ReferenceRouter: ...


class Reference(Protocol):
    def __getattr__(self, name: str) -> RouterFactory: ...


async def default_chunks(
    router: ReferenceRouter, options: dict[str, JsonValue] | None,
) -> list[SerializedChunk]:
    result = await router.acompletion(
        model=CHAT, messages=PROMPT, stream=True, stream_options=options,
    )
    return [chunk async for chunk in result]


def record_mock_chunk(chunks: list[ModelResponseStream], chunk: ModelResponseStream) -> None:
    chunks.append(chunk)
    params = JSON_OBJECT.validate_python(hidden(chunks[0], None))
    if chunk.get("usage") is None or "provider_response_model" in params:
        assert params["response_cost"] is None
    else:
        assert params["response_cost"] == pytest.approx(0.00009)


async def read_async_mock_stream(
    call: Awaitable[ModelResponse | RouterStream],
) -> list[ModelResponseStream]:
    chunks: list[ModelResponseStream] = []
    async with aclosing(stream_of(await call)) as stream:
        async for chunk in stream:
            record_mock_chunk(chunks, chunk)
        assert await anext(stream, None) is None
        assert hidden(stream, "model_id") == "east"
    return chunks


@pytest.mark.parametrize("options", STREAM_OPTIONS)
@pytest.mark.parametrize("model", ["custom", None])
def test_streams_mock(
    live: Live, options: dict[str, JsonValue] | None, model: str | None,
) -> None:
    mock = stream_mock(model)
    types: LiteLLMSync = importlib.import_module("litellm.types.utils")
    litellm: Reference = importlib.import_module("litellm")
    supplied = types.ModelResponseStream(**mock.model_dump(exclude_none=True))
    entry = deployment(CHAT, STREAM_MODEL, live.chat_url, GOOD_KEY)
    entry["model_info"] = {"id": "east"}
    ours = Router(
        model_list=[entry], default_litellm_params={"mock_response": mock}, num_retries=0,
    )
    router = litellm.Router(
        model_list=[entry], default_litellm_params={"mock_response": supplied}, num_retries=0,
    )
    result = router.completion(model=CHAT, messages=PROMPT, stream=True, stream_options=options)
    reference = list(result), asyncio.run(default_chunks(router, options))

    sync = ours.completion(CHAT, PROMPT, stream=True, stream_options=options)
    synchronous: list[ModelResponseStream] = []
    stream = stream_of(sync)
    for item in stream:
        record_mock_chunk(synchronous, item)
    assert next(stream, None) is None
    call = ours.acompletion(CHAT, PROMPT, stream=True, stream_options=options)
    chunks = asyncio.run(read_async_mock_stream(call))
    for sequence, expected in zip((synchronous, chunks), reference, strict=True):
        check_stream_mock(expected, options)
        check_stream_mock(sequence, options)
        assert hidden(sequence[0], "response_cost") == hidden(expected[0], "response_cost")
        for chunk in sequence:
            assert hidden(chunk, "model_id") == "east"
            assert hidden(chunk, "api_base") == ""
            assert hidden(chunk, "custom_llm_provider") == "openai"
            assert hidden(chunk, "additional_headers") == {}
        assert hidden(sequence[-1], "response_cost") is None


@pytest.mark.parametrize("options", STREAM_OPTIONS)
@pytest.mark.parametrize("model", ["custom", None])
def test_streams_mock_final_cost(options: dict[str, JsonValue] | None, model: str | None) -> None:
    for chunks in mock_sequences(stream_mock(model), options):
        initial = hidden(chunks[0], "response_cost")
        if model is None:
            assert initial == pytest.approx(0.00009)
        else:
            assert initial is None
        assert hidden(chunks[1], "response_cost") is None


def hidden_usage(chunk: ModelResponseStream) -> Usage:
    match chunk["_hidden_params"]:
        case {"usage": Usage() as counts}:
            return counts
        case object():
            raise AssertionError("expected a hidden Usage model")


def check_preliminary_usage(finish: ModelResponseStream) -> None:
    initial = hidden_usage(finish)
    tokens = [initial.prompt_tokens, initial.completion_tokens, initial.total_tokens]
    assert tokens == [21, 13, 34]
    assert initial.get("cost") is None
    assert initial.completion_tokens_details is None


async def finished_mock(mock: ModelResponseStream) -> ModelResponseStream:
    result = await acompletion(STREAM_MODEL, PROMPT, stream=True, mock_response=mock)
    stream = stream_response(result)
    finish = await anext(stream)
    check_preliminary_usage(finish)
    assert await anext(stream, None) is None
    return finish


def test_streams_finish_usage() -> None:
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    mock = ModelResponseStream(
        choices=choices, usage={"prompt_tokens": 21, "completion_tokens": 13},
    )
    stream = stream_response(completion(STREAM_MODEL, PROMPT, stream=True, mock_response=mock))
    synchronous = next(stream)
    check_preliminary_usage(synchronous)
    assert next(stream, None) is None
    for finish in (synchronous, asyncio.run(finished_mock(mock))):
        counts = hidden_usage(finish)
        details = counts.completion_tokens_details
        assert details is not None
        assert details.reasoning_tokens == 0
        assert details.text_tokens == counts.completion_tokens
        assert [counts.prompt_tokens, counts.completion_tokens, counts.total_tokens] == [21, 13, 34]
        assert counts.cost == pytest.approx(0.0001825)


def test_streams_finish_no_usage() -> None:
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    for (finish,) in mock_sequences(ModelResponseStream(choices=choices)):
        counts = hidden_usage(finish)
        assert counts.total_tokens == 0
        assert counts.get("cost") is None
        assert hidden(finish, "response_cost") is None


@pytest.mark.parametrize(("reason", "expected"), [(None, "stop"), ("tool_calls", "tool_calls")])
def test_streams_tool_calls_finish(reason: str | None, expected: str) -> None:
    tools: list[JsonValue] = [
        {
            "id": "call_lookup",
            "type": "function",
            "function": {"name": "lookup", "arguments": "{}"},
        },
    ]
    choices: list[JsonValue] = [{"delta": {"tool_calls": tools}, "finish_reason": reason}]
    for delta, finish in mock_sequences(ModelResponseStream(choices=choices)):
        calls = delta.choices[0].delta.tool_calls
        assert calls is not None
        assert calls[0].id == "call_lookup"
        assert delta.choices[0].finish_reason is None
        assert finish.choices[0].finish_reason == expected


def test_streams_hidden_usage() -> None:
    for chunks in mock_sequences(stream_mock()):
        assert hidden_usage(chunks[-1]).total_tokens == 0
    for chunks in mock_sequences(stream_mock(), {"include_usage": False}):
        assert "usage" not in JSON_OBJECT.validate_python(hidden(chunks[-1], None))


def test_streams_reported_usage() -> None:
    choices: list[JsonValue] = [{"delta": {"content": "part"}}]
    reported: dict[str, JsonValue] = {
        "prompt_tokens": 21, "completion_tokens": 13, "total_tokens": 34,
    }
    mock = ModelResponseStream(choices=choices, usage=reported)
    sync, asynchronous = mock_sequences(mock, {"include_usage": True})
    counts = hidden_usage(sync[0]).model_dump()
    assert {key: counts[key] for key in reported} == reported
    assert hidden(sync[0], "response_cost") is None
    assert hidden(asynchronous[0], "response_cost") is None
    assert "usage" not in JSON_OBJECT.validate_python(hidden(asynchronous[0], None))


@pytest.mark.parametrize("finished", [True, False])
def test_streams_mock_hidden(*, finished: bool) -> None:
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    mock = ModelResponseStream(choices=choices)
    mock["_hidden_params"] = {"provider_specific_fields": {"tag": "x"}, "is_finished": finished}
    for finish, closing in mock_sequences(mock, {"include_usage": True}):
        assert finish.choices[0].finish_reason == "length"
        if finished:
            assert hidden(finish, "provider_specific_fields") == {"tag": "x"}
            assert closing.get("usage") is not None
        else:
            assert closing.get("usage") is None


@pytest.mark.parametrize(
    ("total", "reported", "expected"), [(9, None, 5), (3, None, 3), (9, 2, 2)],
)
def test_streams_reasoning_counts(total: int, reported: int | None, expected: int) -> None:
    choices: list[JsonValue] = [{"delta": {"reasoning_content": "你好世界"}}]
    usage: dict[str, JsonValue] = {"prompt_tokens": 8, "completion_tokens": total}
    if reported is not None:
        usage["completion_tokens_details"] = {
            "reasoning_tokens": reported, "text_tokens": total - reported,
        }
    mock = ModelResponseStream(choices=choices, usage=usage)
    for chunks in mock_sequences(mock, {"include_usage": True}):
        counts = JSON_OBJECT.validate_python(chunks[-1].model_dump()["usage"])
        details = JSON_OBJECT.validate_python(counts["completion_tokens_details"])
        assert counts["completion_tokens"] == total
        assert details["reasoning_tokens"] == expected
        assert details["text_tokens"] == total - expected


@pytest.mark.parametrize(
    ("reported", "usage", "price"),
    [
        (
            "claude-sonnet-4-6",
            {"prompt_tokens": 100, "completion_tokens": 1, "inference_geo": "us"},
            0.0003465,
        ),
        (
            None,
            {
                "prompt_tokens": 0,
                "completion_tokens": 0,
                "server_tool_use": {"web_search_requests": 1},
            },
            0.01,
        ),
        (None, {"server_tool_use": {"web_search_requests": 1}, "cost": 0.25}, 0.25),
    ],
)
def test_streams_billed_model(
    reported: str | None, usage: dict[str, JsonValue], price: float,
) -> None:
    model = "anthropic/claude-sonnet-4-5"
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    mock = ModelResponseStream(model=reported, choices=choices, usage=usage)
    for finish, closing in mock_sequences(mock, {"include_usage": True}, model=model):
        assert finish.choices[0].finish_reason == "length"
        billed = JSON_OBJECT.validate_python(closing.model_dump()["usage"])
        assert billed["cost"] == pytest.approx(price)


def test_streams_claude_search() -> None:
    usage: dict[str, JsonValue] = {
        "prompt_tokens": 0, "completion_tokens": 0,
        "server_tool_use": {"web_search_requests": 2},
    }
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    mock = ModelResponseStream(choices=choices, usage=usage)
    model = "vertex_ai/claude-opus-4-5"
    for _, closing in mock_sequences(mock, {"include_usage": True}, model=model):
        billed = JSON_OBJECT.validate_python(closing.model_dump()["usage"])
        assert billed["cost"] == pytest.approx(0.02)


@pytest.mark.parametrize(
    ("searches", "details", "delta", "price"),
    [
        (None, None, {}, None),
        (0, None, {}, 0.003),
        (2, None, {}, 0.013),
        (None, {"web_search_requests": 0}, {}, 0.003),
        (None, None, {"annotations": [{"type": "url_citation"}]}, 0.003),
        (None, None, {"annotations": [{"type": "file_citation"}]}, None),
    ],
)
def test_streams_groq_browser(
    searches: int | None, details: dict[str, JsonValue] | None,
    delta: dict[str, JsonValue], price: float | None,
) -> None:
    tools: dict[str, JsonValue] = {"browser_open_requests": 3}
    if searches is not None:
        tools["web_search_requests"] = searches
    usage: dict[str, JsonValue] = {
        "prompt_tokens": 0, "completion_tokens": 0,
        "server_tool_use": tools, "prompt_tokens_details": details,
    }
    choices: list[JsonValue] = [{"delta": delta, "finish_reason": "length"}]
    mock = ModelResponseStream(choices=choices, usage=usage)
    for chunks in mock_sequences(mock, {"include_usage": True}, model="groq/openai/gpt-oss-120b"):
        billed = JSON_OBJECT.validate_python(chunks[-1].model_dump()["usage"])
        assert billed["total_tokens"] == 0
        if price is None:
            assert "cost" not in billed
        else:
            assert billed["cost"] == pytest.approx(price)


@pytest.mark.parametrize(
    ("model", "tools", "details", "price"),
    [
        ("gemini-2.5-flash", 2, None, 0.0350049),
        ("gemini-2.5-flash", 0, {"google_maps_grounding_requests": 2}, 0.0250049),
        ("gemini-2.5-flash", 2, {"web_search_requests": 0}, 0.0350049),
        (
            "gemini-2.5-computer-use-preview-10-2025", 2,
            {"google_maps_grounding_requests": 2}, 0.06002,
        ),
        ("gemini-robotics-er-2-preview", 0, {"google_maps_grounding_requests": 2}, 0.028013),
        (
            "gemini-3-flash-preview",
            4,
            {"web_search_requests": 2, "google_maps_grounding_requests": 1},
            0.042007,
        ),
    ],
)
def test_streams_grounding_cost(
    model: str, tools: int, details: dict[str, JsonValue] | None, price: float,
) -> None:
    usage: dict[str, JsonValue] = {
        "prompt_tokens": 8, "completion_tokens": 1, "prompt_tokens_details": details,
        "server_tool_use": {"web_search_requests": tools},
    }
    choices: list[JsonValue] = [{"delta": {"content": "hi"}}]
    mock = ModelResponseStream(choices=choices, usage=usage)
    sequences = mock_sequences(mock, {"include_usage": True}, model=f"gemini/{model}")
    for delta, finish, closing in sequences:
        assert delta.choices[0].delta.content == "hi"
        assert finish.choices[0].finish_reason == "stop"
        billed = JSON_OBJECT.validate_python(closing.model_dump()["usage"])
        assert billed["cost"] == pytest.approx(price)


def test_streams_custom_tier() -> None:
    tiers: list[JsonValue] = [
        {"range": [0, 100], "input_cost_per_token": 0.5, "output_cost_per_token": 0.7},
    ]
    choices: list[JsonValue] = [{"delta": {"content": "hi"}}]
    mock = ModelResponseStream(choices=choices)
    options: dict[str, JsonValue] = {"include_usage": True}
    response = completion(
        STREAM_MODEL, PROMPT, stream=True, mock_response=mock, stream_options=options,
        input_cost_per_token=0.1, output_cost_per_token=0.2, tiered_pricing=tiers,
    )
    closing = list(stream_response(response))[-1]
    counts = JSON_OBJECT.validate_python(closing.model_dump()["usage"])
    assert [counts["prompt_tokens"], counts["completion_tokens"]] == [8, 1]
    assert counts["cost"] == pytest.approx(4.7)


def test_streams_deployment_rates(live: Live) -> None:
    entry = deployment(CHAT, STREAM_MODEL, live.chat_url, GOOD_KEY)
    entry["model_info"] = {"id": "east", "input_cost_per_token": 0.1, "output_cost_per_token": 0.2}
    router = Router(model_list=[entry], num_retries=0)
    choices: list[JsonValue] = [{"delta": {"content": "hi"}}]
    mock = ModelResponseStream(model="custom", choices=choices)
    options: dict[str, JsonValue] = {"include_usage": True}
    sync = router.completion(CHAT, PROMPT, stream=True, mock_response=mock, stream_options=options)
    call = router.acompletion(CHAT, PROMPT, stream=True, mock_response=mock, stream_options=options)
    synchronous: list[ModelResponseStream] = []
    for item in stream_of(sync):
        record_mock_chunk(synchronous, item)
    for chunks in (synchronous, asyncio.run(read_async_mock_stream(call))):
        assert hidden(chunks[0], "model_id") == "east"
        billed = JSON_OBJECT.validate_python(chunks[-1].model_dump()["usage"])
        assert billed["cost"] == pytest.approx(1.0)


class OversizedMock(ModelResponseStream):
    @override
    def model_dump(self, **kwargs: Unpack[DumpOptions]) -> dict[str, JsonValue]:
        raise AssertionError(f"oversized mock was dumped with {kwargs}")


@pytest.mark.parametrize(
    ("count", "size", "shape"),
    [
        (1, 16 * 1024 * 1024, None), (129, 2, None),
        (1, 16 * 1024 * 1024, "marker"), (1, 16 * 1024 * 1024, "chunk"),
    ],
)
def test_streams_mock_limits(live: Live, count: int, size: int, shape: str | None) -> None:
    mock: dict[str, JsonValue] | OversizedMock
    if shape is not None:
        mock = {"outer": "x" * size}
        if shape == "chunk":
            mock["object"] = "chat.completion.chunk"
        else:
            mock["model_response_stream"] = {}
    else:
        choice: JsonValue = {"delta": {"content": "x" * size}}
        choices: list[JsonValue] = [choice] * count
        payload: dict[str, JsonValue] = {"choices": choices}
        mock = OversizedMock.model_validate(payload)
    defaults: dict[str, CallValue] = {"mock_response": mock} if shape is None else {}
    overrides: dict[str, CallValue] = {} if shape is None else {"mock_response": mock}
    router = Router(
        model_list=[deployment(CHAT, STREAM_MODEL, live.chat_url, GOOD_KEY)],
        default_litellm_params=defaults, num_retries=0,
    )
    message = "mock_response" if shape is None else "^mock_response exceeds byte limit$"
    with pytest.raises(ValueError, match=message):
        completion(STREAM_MODEL, PROMPT, stream=True, mock_response=mock)
    with pytest.raises(ValueError, match=message):
        router.completion(CHAT, PROMPT, stream=True, **overrides)
    with pytest.raises(ValueError, match=message):
        asyncio.run(acompletion(STREAM_MODEL, PROMPT, stream=True, mock_response=mock))
    with pytest.raises(ValueError, match=message):
        asyncio.run(router.acompletion(CHAT, PROMPT, stream=True, **overrides))


class SwitchingSource(ChatSource):
    def __init__(self) -> None:
        self.model = "primary"
        self.closed = False
        self.chunks = iter(["primary", "fallback"])

    @override
    def hidden_params(self) -> str:
        params: dict[str, str] = {"model_id": self.model}
        return json.dumps(params)

    @override
    def next_chunk(self) -> str | None:
        model = next(self.chunks, None)
        if model is None:
            return None
        self.model = model
        return json.dumps(stream_payload(model, model, None))

    @override
    async def anext_chunk(self) -> str | None:
        return self.next_chunk()

    @override
    def close(self) -> None:
        self.closed = True

    @override
    async def aclose(self) -> None:
        self.close()


def test_streams_fallback() -> None:
    source = SwitchingSource()
    stream = RouterStream(source)
    assert hidden(stream, "model_id") == "primary"
    assert next(stream).model == "primary"
    assert next(stream).model == "fallback"
    assert hidden(stream, "model_id") == "fallback"
    source.model = "replacement"
    assert hidden(stream, "model_id") == "replacement"
    assert list(stream) == []
    stream.close()
    assert source.closed


async def follow_fallback(stream: RouterStream | MessagesStream) -> list[JsonValue]:
    async with aclosing(stream):
        return [hidden(stream, "model_id") async for _chunk in stream]


def test_streams_async_fallback() -> None:
    source = SwitchingSource()
    assert asyncio.run(follow_fallback(RouterStream(source))) == ["primary", "fallback"]
    assert source.closed


def test_messages_response(live: Live) -> None:
    answer = asyncio.run(
        live.router.anthropic_messages(
            model=CLAUDE, messages=PROMPT, max_tokens=32, metadata=METADATA
        )
    )
    match answer:
        case dict():
            assert answer["id"] == RESPONSE["id"]
            assert answer["content"] == RESPONSE["content"]
        case MessagesStream() | bytes():
            pytest.fail("expected the messages response dict")
    (call,) = live.messages.calls
    assert call["body"]["metadata"] == METADATA


async def read_messages(router: RouterCalls) -> tuple[bytes, JsonValue]:
    answer = await router.anthropic_messages(CLAUDE, PROMPT, stream=True, max_tokens=32)
    match answer:
        case MessagesStream():
            async with aclosing(answer):
                frames = await drain(answer)
                return b"".join(frames), hidden(answer, "api_base")
        case dict() | bytes():
            raise AssertionError("expected the messages byte stream")


def test_messages_streams(live: Live) -> None:
    body, api_base = asyncio.run(read_messages(live.router))
    assert api_base == live.messages.url
    assert body == STREAM_BYTES


def test_messages_errors(live: Live) -> None:
    with pytest.raises(AuthenticationError) as failure:
        asyncio.run(
            live.router.anthropic_messages(CLAUDE, PROMPT, max_tokens=32, api_key=BAD_KEY)
        )
    assert failure.value.status_code == HTTPStatus.UNAUTHORIZED
    assert type(failure.value.__cause__).__name__ == "NativeError"


class MessageEvents(MessagesSource):
    def __init__(self, events: list[tuple[str, bytes] | NativeError]) -> None:
        self.events = iter(events)
        self.params: dict[str, str] = {"model_id": "initial"}
        self.closed = False

    @override
    def hidden_params(self) -> str:
        return json.dumps(self.params)

    @override
    async def anext_chunk(self) -> bytes | None:
        event = next(self.events, None)
        if event is None:
            return None
        match event:
            case NativeError():
                raise event
            case tuple():
                model, chunk = event
                self.params["model_id"] = model
                return chunk

    @override
    async def aclose(self) -> None:
        self.closed = True


def test_messages_streams_fallback() -> None:
    source = MessageEvents([("primary", b"first"), ("backup", b"second")])
    stream = MessagesStream(source)
    assert hidden(stream, "model_id") == "initial"
    assert asyncio.run(follow_fallback(stream)) == ["primary", "backup"]
    assert source.closed


def test_errors_provider(live: Live) -> None:
    with pytest.raises(BadRequestError) as sync:
        live.router.completion(CHAT, FAIL)
    assert sync.value.status_code == HTTPStatus.BAD_REQUEST
    with pytest.raises(BadRequestError) as asynchronous:
        asyncio.run(live.router.acompletion(CHAT, FAIL))
    assert asynchronous.value.status_code == HTTPStatus.BAD_REQUEST
    assert type(asynchronous.value.__cause__).__name__ == "NativeError"


def test_errors_batch(live: Live) -> None:
    last = Message(role="user", content="last")
    first, failure, third = asyncio.run(
        live.router.abatch_completion_one_model_multiple_requests(CHAT, [PROMPT, FAIL, [last]])
    )
    assert reply(first).choices[0].message.content == "Hi"
    assert hidden(reply(first), "model_id") == "east"
    match failure:
        case BadRequestError():
            assert failure.status_code == HTTPStatus.BAD_REQUEST
        case ModelResponse() | Exception():
            pytest.fail("expected a BadRequestError in the second slot")
    assert reply(third).choices[0].message.content == "last"
    assert asyncio.run(live.router.abatch_completion_one_model_multiple_requests(CHAT, [])) == []


def test_errors_batch_stream(live: Live) -> None:
    (item,) = asyncio.run(
        live.router.abatch_completion_one_model_multiple_requests(CHAT, [PROMPT], stream=True)
    )
    assert type(item).__name__ == "ValueError"
    assert "stream" in str(item)


def test_errors_batch_mock(live: Live) -> None:
    errors = asyncio.run(
        live.router.abatch_completion_one_model_multiple_requests(
            CHAT, [PROMPT, FAIL], mock_response=ValueError("mock failure")
        )
    )
    names = [type(item).__name__ for item in errors]
    assert names == ["InternalServerError", "InternalServerError"]


def test_errors_batch_openai(live: Live) -> None:
    batch = live.router.abatch_completion_one_model_multiple_requests
    supplied = OPENAI.APIError("boom", None, body=None)
    first, second = asyncio.run(batch(CHAT, [PROMPT, FAIL], mock_response=supplied))
    assert first is supplied
    assert second is supplied


def test_errors_batch_arguments(live: Live) -> None:
    batch = live.router.abatch_completion_one_model_multiple_requests
    invalid = asyncio.run(batch(CHAT, [PROMPT, FAIL], unsupported=print))
    assert [type(item) for item in invalid] == [ValidationError, ValidationError]
    client = asyncio.run(batch(CHAT, [PROMPT], client=live.messages))
    assert [type(item) for item in client] == [UnsupportedCallArgument]
    assert asyncio.run(batch(CHAT, [], shared_session=live.messages)) == []


def test_calls_fastest(live: Live) -> None:
    winner = asyncio.run(
        live.router.abatch_completion_fastest_response(f"missing, {CHAT}", PROMPT)
    )
    assert winner.choices[0].message.content == "Hi"
    assert hidden(winner, FASTEST) is True


def test_streams_fastest(live: Live) -> None:
    chunks, fastest = asyncio.run(
        collect_chat(
            live.router.abatch_completion_fastest_response(
                [CHAT, "gpt-group"], PROMPT, stream=True
            ),
            FASTEST,
        )
    )
    assert fastest is True
    check_chunks(chunks)


def test_errors_fastest(live: Live) -> None:
    with pytest.raises(Exception, match="All tasks failed") as raised:
        asyncio.run(live.router.abatch_completion_fastest_response("gpt-group,backup-group", FAIL))
    assert raised.type is Exception


def test_errors_fastest_mock(live: Live) -> None:
    with pytest.raises(Exception, match=r"^All tasks failed$") as caught:
        asyncio.run(
            live.router.abatch_completion_fastest_response(
                [CHAT, "gpt-group"], PROMPT, mock_response=ValueError("mock failure")
            )
        )
    assert caught.type is Exception
    assert type(caught.value.__cause__).__name__ == "InternalServerError"


def rate_limit_error(model: str) -> NativeError:
    payload: dict[str, JsonValue] = {
        "type": "RateLimitError",
        "message": "slow down",
        "model": model,
        "status_code": HTTPStatus.TOO_MANY_REQUESTS,
        "num_retries": RETRIES,
        "max_retries": LIMIT,
    }
    return NativeError(json.dumps(payload))


def test_messages_streams_errors() -> None:
    failure = rate_limit_error(CLAUDE)
    source = MessageEvents([("primary", b"first"), failure])
    with pytest.raises(RateLimitError, match="slow down") as caught:
        asyncio.run(follow_fallback(MessagesStream(source)))
    assert caught.value.__cause__ is failure
    assert caught.value.model == CLAUDE
    assert caught.value.num_retries == RETRIES
    assert caught.value.max_retries == LIMIT
    assert source.closed


class BrokenSource(SwitchingSource):
    @override
    def next_chunk(self) -> str | None:
        raise rate_limit_error(CHAT)


def test_errors_streams() -> None:
    with pytest.raises(RateLimitError, match="slow down") as caught:
        next(RouterStream(BrokenSource()))
    assert caught.value.model == CHAT
    assert caught.value.num_retries == RETRIES
    assert caught.value.max_retries == LIMIT
    with pytest.raises(RateLimitError) as asynchronous:
        asyncio.run(follow_fallback(RouterStream(BrokenSource())))
    assert asynchronous.value.num_retries == RETRIES
    assert asynchronous.value.max_retries == LIMIT
