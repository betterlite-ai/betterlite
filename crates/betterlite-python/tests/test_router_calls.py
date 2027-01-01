import asyncio
import importlib
import json
import logging
from collections.abc import AsyncIterator, Awaitable, Iterator
from contextlib import aclosing
from http import HTTPStatus
from typing import Final, NamedTuple, TypeVar

import httpx
import pytest
from completion_server import (
    GOOD_KEY,
    OPENAI,
    STREAM_PARTS,
    CallArgument,
    LiteLLMSync,
    model_response,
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
from test_mock_pricing import (
    HI,
    Reference,
    ReferenceRouter,
    check_preliminary_usage,
    final_usage,
    finished_mock,
    guarded,
    hidden_usage,
    oversized_mock,
    routed_cost,
    streamed,
)
from test_native_router_call import RouterServer, deployment, prepare_env, router_for
from typing_extensions import override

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
from betterlite.types.utils import Message, ModelResponse, ModelResponseStream

CHAT: Final = "backup-group"
CLAUDE: Final = "claude-group"
PROMPT: Final[list[dict[str, JsonValue] | Message]] = [{"role": "user", "content": "Hi"}]
FAIL: Final[list[dict[str, JsonValue] | Message]] = [{"role": "user", "content": "fail"}]
FASTEST: Final = "fastest_response_batch_completion"
RETRIES: Final = 2
LIMIT: Final = 5
ROUTED: Final[dict[str, JsonValue]] = {
    "model_name": CHAT, "litellm_params": {"model": STREAM_MODEL}, "model_info": {"id": "east"},
}
TIER: Final[dict[str, JsonValue]] = {
    "range": [0, 100], "input_cost_per_token": 0.5, "output_cost_per_token": 0.7,
    "name": "standard",
}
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
        "timeout": httpx.Timeout(10, connect=1), "response_format": Answer, "mock_response": mock,
        "metadata": METADATA, "priority": 0, "stream": False, "user": None,
        "litellm_logging_obj": print, "acompletion": True,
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
    call = live.router.acompletion(CHAT, PROMPT, stream=True)
    chunks, model_id = asyncio.run(collect_chat(call, "model_id"))
    assert model_id == "east"
    check_chunks(chunks)

async def default_chunks(
    router: ReferenceRouter, options: dict[str, JsonValue] | None,
) -> list[SerializedChunk]:
    result = await router.acompletion(
        model=CHAT, messages=PROMPT, stream=True, stream_options=options)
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

def mock_replies(router: Router | None, mock: CallValue, *, stream: bool) -> list[ModelResponse]:
    if router is None:
        sync = model_response(completion(STREAM_MODEL, PROMPT, stream=stream, mock_response=mock))
        call = acompletion(STREAM_MODEL, PROMPT, stream=stream, mock_response=mock)
        return [sync, model_response(asyncio.run(call))]
    routed = router.acompletion(CHAT, PROMPT, stream=stream, mock_response=mock)
    first = reply(router.completion(CHAT, PROMPT, stream=stream, mock_response=mock))
    responses = [first, reply(asyncio.run(routed))]
    assert all(hidden(answer, "model_id") == "east" for answer in responses)
    assert all("_hidden_params" not in answer.model_dump() for answer in responses)
    return responses

@pytest.mark.parametrize("routed", [False, True])
def test_streams_mock_response(*, routed: bool) -> None:
    entry = ROUTED if routed else None
    choice: dict[str, JsonValue] = {"index": 1, "finish_reason": "length"}
    choices: list[JsonValue] = [{**choice, "message": {"content": "known"}}]
    usage: dict[str, JsonValue] = {"prompt_tokens": 21, "completion_tokens": 13, "total_tokens": 34}
    data: dict[str, JsonValue] = {"id": "chatcmpl-known", "choices": choices, "usage": usage}
    data["object"] = "chat.completion"
    for sync in (True, False):
        views: list[list[dict[str, JsonValue]]] = []
        for library in ("betterlite", "litellm"):
            chunks = asyncio.run(streamed(library, entry, data, {"model": STREAM_MODEL}, sync=sync))
            dumps = [item.model_dump_json(exclude_none=True) for item in chunks]
            views.append([JSON_OBJECT.validate_json(text) for text in dumps])
        for view in views[0] + views[1]:
            view.pop("created")
        closings = [JSON_OBJECT.validate_python(view[-1].pop("usage")) for view in views]
        assert closings[0].pop("cost") == pytest.approx(closings[1].pop("cost"))
        assert closings[0] == closings[1]
        assert (closings[0]["prompt_tokens"], closings[0]["completion_tokens"]) == (21, 13)
        assert views[0] == views[1]
        assert views[0][0]["id"] == "chatcmpl-known"
        assert not any("usage" in view for view in views[0])
    router = Router(model_list=[ROUTED], default_litellm_params={"stream": True}) if entry else None
    detail: list[JsonValue] = [{"message": {"content": "known", "reasoning_content": "think"}}]
    reported = 0.25
    original = ModelResponse(id="chatcmpl-known", choices=detail, usage={**usage, "cost": reported})
    for answer in mock_replies(router, original, stream=False):
        assert answer.id == "chatcmpl-known"
        assert answer.choices[0].message.content == "known"
        assert answer.choices[0].message.reasoning_content == "think"
        assert JSON_OBJECT.validate_python(answer.model_dump()["usage"])["cost"] == reported
    marker: dict[str, JsonValue] = {"model_response_stream": {}}
    for answer in mock_replies(router, marker, stream=True):
        assert answer.object == "chat.completion"
        assert answer.get("model_response_stream") == marker["model_response_stream"]
    if router is not None:
        defaults: list[dict[str, CallValue]] = [{}, {"stream": None}]
        for options in defaults:
            known = stream_of(router.completion(CHAT, PROMPT, mock_response=original, **options))
            assert next(known).id == "chatcmpl-known"

@pytest.mark.parametrize("routed", [False, True])
def test_streams_dictionary(*, routed: bool) -> None:
    router = Router(model_list=[ROUTED]) if routed else None
    notes: list[JsonValue] = [{"type": "url_citation"}]
    details: dict[str, JsonValue] = {"cached_tokens": 3}
    choices: list[JsonValue] = [{"message": {"content": "known", "annotations": notes}}]
    usage: dict[str, JsonValue] = {"prompt_tokens": 8, "prompt_tokens_details": details}
    finished: dict[str, JsonValue] = {"choices": choices, "usage": usage}
    for answer in mock_replies(router, finished, stream=True):
        assert answer.choices[0].message.annotations == notes
        reported = JSON_OBJECT.validate_python(answer.model_dump()["usage"])
        breakdown = JSON_OBJECT.validate_python(reported["prompt_tokens_details"])
        assert breakdown["cached_tokens"] == details["cached_tokens"]

def test_streams_unselected_dict() -> None:
    text = "deferred" * 100
    with guarded(text):
        default: CallValue = {"choices": [{"message": {"content": text}}]}
        router = Router(model_list=[ROUTED], default_litellm_params={"mock_response": default})
        response = reply(router.completion(CHAT, PROMPT, mock_response="ok"))
        assert response.choices[0].message.content == "ok"

@pytest.mark.parametrize("finished", [False, True])
def test_streams_mock_default(*, finished: bool) -> None:
    outer = "x" * 16 * 1024 * 1024
    default: CallValue = {"model_response_stream": {}, "outer": outer}
    if finished:
        default = ModelResponse(choices=[{"message": {"content": outer}}])
    with guarded(outer):
        router = Router(model_list=[ROUTED], default_litellm_params={"mock_response": default})
        override = router.completion(CHAT, PROMPT, stream=True, mock_response=stream_mock())
        check_stream_mock(list(stream_of(override)), None)
        with pytest.raises(ValueError, match=r"^mock_response exceeds byte limit$"):
            router.completion(CHAT, PROMPT, stream=True)
        with pytest.raises(ValueError, match=r"^mock_response exceeds byte limit$"):
            asyncio.run(router.acompletion(CHAT, PROMPT, stream=True))
        with pytest.raises(ValueError, match=r"^mock_response exceeds byte limit$"):
            completion(STREAM_MODEL, PROMPT, stream=True, mock_response=default)

# the SDK counts a tier table as compact UTF-8 JSON, so PAD more name bytes reach exactly 64 KiB
UNNAMED: Final[list[JsonValue]] = [{**TIER, "name": ""}]
PAD: Final = 64 * 1024 - len(json.dumps(UNNAMED, separators=(",", ":")))

@pytest.mark.parametrize("entry", [None, ROUTED])
@pytest.mark.parametrize("nested", [False, True])
@pytest.mark.parametrize(("name", "count", "message"), [
    ("standard", 129, "too many pricing tiers"), ("x" * (PAD + 1), 1, "byte limit"),
    ("中" * 9000 + "x" * (PAD - 26999), 1, "byte limit"), ("x" * PAD, 1, None),
    ("中" * 9000 + "x" * (PAD - 27000), 1, None)])
def test_streams_tier_limits(entry: dict[str, JsonValue] | None, *, nested: bool, name: str,
                             count: int, message: str | None) -> None:
    tiers: list[JsonValue] = [{**TIER, "name": name}] * count
    options: dict[str, CallArgument] = {"model": STREAM_MODEL, "tiered_pricing": tiers}
    if nested:
        options = {"model": STREAM_MODEL, "model_info": {"tiered_pricing": tiers}}
    forms: list[dict[str, CallArgument]] = [
        {}, {"mock_response": "hi"}, {"mock_response": None, "mock_tool_calls": [{"id": "x"}]}]
    for sync in (True, False):
        if message is None:
            asyncio.run(streamed("betterlite", entry, HI, options, sync=sync))
        for form in forms if message is not None else []:
            with guarded(tiers), pytest.raises(ValueError, match=message):
                asyncio.run(streamed("betterlite", entry, HI, {**options, **form}, sync=sync))

@pytest.mark.parametrize("options", STREAM_OPTIONS)
@pytest.mark.parametrize("model", ["custom", None])
def test_streams_mock(live: Live, options: dict[str, JsonValue] | None, model: str | None) -> None:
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

def test_streams_finish_usage() -> None:
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    given: dict[str, JsonValue] = {"prompt_tokens": 21, "completion_tokens": 13}
    mock = ModelResponseStream(choices=choices, usage=given)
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
    function: dict[str, JsonValue] = {"name": "lookup", "arguments": "{}"}
    tools: list[JsonValue] = [{"id": "call_lookup", "type": "function", "function": function}]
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
        "prompt_tokens": 21, "completion_tokens": 13, "total_tokens": 34}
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

@pytest.mark.parametrize(("total", "reported", "expected"), [(9, None, 5), (3, None, 3), (9, 2, 2)])
def test_streams_reasoning_counts(total: int, reported: int | None, expected: int) -> None:
    choices: list[JsonValue] = [{"delta": {"reasoning_content": "你好世界"}}]
    usage: dict[str, JsonValue] = {"prompt_tokens": 8, "completion_tokens": total}
    if reported is not None:
        usage["completion_tokens_details"] = {
            "reasoning_tokens": reported, "text_tokens": total - reported}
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
        ("claude-sonnet-4-6",
         {"prompt_tokens": 100, "completion_tokens": 1, "inference_geo": "us"}, 0.0003465),
        (
            None,
            {"prompt_tokens": 0, "completion_tokens": 0,
             "server_tool_use": {"web_search_requests": 1}},
            0.01),
        (None, {"server_tool_use": {"web_search_requests": 1}, "cost": 0.25}, 0.25),
    ],
)
def test_streams_billed_model(
        reported: str | None, usage: dict[str, JsonValue], price: float) -> None:
    model = "anthropic/claude-sonnet-4-5"
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    mock = ModelResponseStream(model=reported, choices=choices, usage=usage)
    for finish, closing in mock_sequences(mock, {"include_usage": True}, model=model):
        assert finish.choices[0].finish_reason == "length"
        billed = JSON_OBJECT.validate_python(closing.model_dump()["usage"])
        assert billed["cost"] == pytest.approx(price)

@pytest.mark.parametrize("routed", [False, True])
def test_streams_claude_search(*, routed: bool) -> None:
    usage: dict[str, JsonValue] = {"prompt_tokens": 0, "completion_tokens": 0}
    usage["server_tool_use"] = {"web_search_requests": 2}
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    model = "vertex_ai/claude-opus-4-5"
    entry: dict[str, JsonValue] = {"model_name": CLAUDE, "litellm_params": {"model": model}}
    data: dict[str, JsonValue] = {"choices": choices, "usage": usage}
    target = entry if routed else None
    billed = asyncio.run(final_usage("betterlite", target, data, {"model": model}))
    assert [row["cost"] for row in billed] == pytest.approx((0.02, 0.02))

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
        searches: int | None, details: dict[str, JsonValue] | None, delta: dict[str, JsonValue],
        price: float | None) -> None:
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
        ("gemini-2.5-computer-use-preview-10-2025", 2,
         {"google_maps_grounding_requests": 2}, 0.06002),
        ("gemini-robotics-er-2-preview", 0, {"google_maps_grounding_requests": 2}, 0.028013),
        ("gemini-3-flash-preview", 4,
         {"web_search_requests": 2, "google_maps_grounding_requests": 1}, 0.042007),
    ],
)
def test_streams_grounding_cost(
        model: str, tools: int, details: dict[str, JsonValue] | None, price: float) -> None:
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
    # the pair stays registered for the interpreter, so it goes on a model no other test bills
    options: dict[str, CallArgument] = {"model": "openai/gpt-4o-2024-08-06"}
    options.update(tiered_pricing=[TIER], input_cost_per_token=0.1, output_cost_per_token=0.2)
    billed = asyncio.run(final_usage("betterlite", None, HI, options))
    assert [(row["prompt_tokens"], row["completion_tokens"]) for row in billed] == [(8, 1)] * 2
    assert [row["cost"] for row in billed] == pytest.approx((4.7, 4.7))

@pytest.mark.parametrize(
    ("info", "cost"),
    [
        ({"id": "pair", "input_cost_per_token": 0.1, "output_cost_per_token": 0.2}, 1.0),
        ({"id": "tier", "tiered_pricing": [TIER]}, 4.7),
        ({"id": "input", "input_cost_per_token": 0.1}, None),
        ({"id": "output", "output_cost_per_token": 0.2}, None),
    ],
)
def test_streams_deployment_rates(info: dict[str, JsonValue], cost: float | None) -> None:
    entry: dict[str, JsonValue] = {**ROUTED, "model_info": info}
    ours = [usage["cost"] for usage in asyncio.run(final_usage("betterlite", entry, HI, {}))]
    expected: list[float] = [cost, cost] if cost is not None else [
        usage["cost"] for usage in asyncio.run(final_usage("litellm", entry, HI, {}))]
    assert ours == pytest.approx(expected)

def test_streams_direct_info() -> None:
    info: dict[str, JsonValue] = {"input_cost_per_token": 0.1, "output_cost_per_token": 0.2}
    options: dict[str, CallArgument] = {"model": STREAM_MODEL, "model_info": info}
    entry: dict[str, JsonValue] = {**ROUTED, "model_info": {**info, "id": "info"}}
    runs = [final_usage("betterlite", None, HI, options), final_usage("betterlite", entry, HI, {})]
    costs = [usage["cost"] for run in runs for usage in asyncio.run(run)]
    assert costs == pytest.approx((0.00003, 0.00003, 1.0, 1.0))

@pytest.mark.parametrize("sync", [True, False])
def test_streams_router_registry(*, sync: bool) -> None:
    model = f"openai/price-shared-{sync}"
    params: dict[str, JsonValue] = {"model": model}
    entry: dict[str, JsonValue] = {"model_name": CHAT, "litellm_params": params}
    first = Router(model_list=[entry], num_retries=0)
    completion(
        model, PROMPT, mock_response="ok", input_cost_per_token=0.1, output_cost_per_token=0.2,
    )
    assert routed_cost(first, CHAT) == pytest.approx(1.0)
    deployment = f"retained-{sync}"
    entry["model_info"] = {"id": deployment, "input_cost_per_token": 0.5}
    router = Router(model_list=[entry], num_retries=0)
    rates: dict[str, CallValue] = {"input_cost_per_token": 0.3, "output_cost_per_token": 0.4}
    if sync:
        router.completion(CHAT, PROMPT, mock_response="ok", **rates)
    else:
        asyncio.run(router.acompletion(CHAT, PROMPT, mock_response="ok", **rates))
    assert routed_cost(router, CHAT) == pytest.approx(2.8)
    assert routed_cost(Router(model_list=[entry]), CHAT) == pytest.approx(4.4)
    shared = asyncio.run(final_usage("betterlite", None, HI, {"model": model}))
    assert [row["cost"] for row in shared] == pytest.approx((1.0, 1.0))

@pytest.mark.parametrize("sync", [True, False])
def test_streams_raised_prices(*, sync: bool) -> None:
    info: dict[str, JsonValue] = {"id": f"raised-{sync}", "input_cost_per_token": 0.5}
    entry: dict[str, JsonValue] = {**ROUTED, "model_info": info}
    router = Router(model_list=[entry], num_retries=0)
    rates: dict[str, CallValue] = {"input_cost_per_token": 0.1, "output_cost_per_token": 0.2}
    error = RateLimitError("slow down", "openai", CHAT)
    if sync:
        with pytest.raises(RateLimitError):
            router.completion(CHAT, PROMPT, mock_response="litellm.RateLimitError", **rates)
    else:
        with pytest.raises(RateLimitError):
            asyncio.run(router.acompletion(CHAT, PROMPT, mock_response=error, **rates))
    missing = "no-such-group"
    with pytest.raises(BadRequestError) as failure:
        router.completion(missing, PROMPT, mock_response="litellm.RateLimitError", **rates)
    with pytest.raises(BadRequestError) as async_failure:
        asyncio.run(router.acompletion(missing, PROMPT, mock_response=error, **rates))
    assert async_failure.value.status_code == failure.value.status_code == HTTPStatus.BAD_REQUEST
    assert routed_cost(router, CHAT) == pytest.approx(1.0)
    assert routed_cost(Router(model_list=[entry]), CHAT) == pytest.approx(4.2)
    direct = asyncio.run(final_usage("betterlite", None, HI, {"model": STREAM_MODEL}))
    assert [row["cost"] for row in direct] == pytest.approx((0.00003, 0.00003))

def test_streams_foreign_error() -> None:
    error = OPENAI.APIError("refused", None, body=None)
    info: dict[str, JsonValue] = {"id": "foreign", "output_cost_per_token": 0.3}
    entry: dict[str, JsonValue] = {**ROUTED, "model_info": info}
    router = Router(model_list=[entry], num_retries=0)
    with pytest.raises(error.__class__) as raised:
        asyncio.run(router.acompletion(
            CHAT, PROMPT, mock_response=error, input_cost_per_token=0.1, output_cost_per_token=0.2,
        ))
    assert raised.value is error
    assert routed_cost(router, CHAT) == pytest.approx(1.0)
    assert routed_cost(Router(model_list=[entry]), CHAT) == pytest.approx(1.1)

def test_streams_deployed_tools() -> None:
    params: dict[str, JsonValue] = {
        "model": "gemini/gemini-2.5-flash", "google_maps_grounding_cost_per_query": 0.3,
        "search_context_cost_per_query": {"search_context_size_medium": 0.4},
    }
    info: dict[str, JsonValue] = {
        "id": "tool-rates", "input_cost_per_token": 0.1, "output_cost_per_token": 0.2,
    }
    entry: dict[str, JsonValue] = {
        "model_name": CHAT, "litellm_params": params, "model_info": info,
    }
    router = Router(model_list=[entry])
    visible = router.model_list[0]["model_info"]
    assert "search_context_cost_per_query" not in visible
    assert "google_maps_grounding_cost_per_query" not in visible
    usage: dict[str, JsonValue] = {
        "prompt_tokens": 8, "completion_tokens": 1, "server_tool_use": {"web_search_requests": 2},
        "prompt_tokens_details": {"google_maps_grounding_requests": 2},
    }
    # The caller's lone tool rate does not qualify to replace the deployment registration.
    options: dict[str, CallArgument] = {"google_maps_grounding_cost_per_query": 0.9}
    rows = asyncio.run(final_usage("betterlite", entry, {**HI, "usage": usage}, options))
    assert [row["cost"] for row in rows] == pytest.approx((1.7, 1.7))

def test_streams_custom_grounding() -> None:
    usage: dict[str, JsonValue] = {"prompt_tokens": 8, "completion_tokens": 1}
    usage["server_tool_use"] = {"web_search_requests": 2}
    usage["prompt_tokens_details"] = {"google_maps_grounding_requests": 2}
    data: dict[str, JsonValue] = {"choices": [{"delta": {"content": "hi"}}], "usage": usage}
    # registered rates outlive the call, so the second pass puts the catalog's back
    cases = ((0.1, 0.2, 0.4, 0.3, 1.7), (3e-7, 2.5e-6, 0.035, 0.025, 0.0600049))
    for given, taken, search, maps, total in cases:
        options: dict[str, CallArgument] = {
            "model": "gemini/gemini-2.5-flash", "input_cost_per_token": given,
            "output_cost_per_token": taken, "google_maps_grounding_cost_per_query": maps,
            "search_context_cost_per_query": {"search_context_size_medium": search}}
        billed = asyncio.run(final_usage("betterlite", None, data, options))
        assert [row["cost"] for row in billed] == pytest.approx((total, total))

def test_streams_search_preview() -> None:
    counts: dict[str, JsonValue] = {"prompt_tokens": 8, "completion_tokens": 1}
    searched: dict[str, JsonValue] = {**counts, "server_tool_use": {"web_search_requests": 2}}
    cited: list[JsonValue] = [{"delta": {"annotations": [{"type": "url_citation"}]}}]
    calls: list[dict[str, JsonValue]] = [
        {**HI, "usage": counts}, {**HI, "usage": searched}, {"choices": cited, "usage": counts}]
    options: dict[str, CallArgument] = {"model": "openai/gpt-4o-search-preview"}
    billed = [asyncio.run(final_usage("betterlite", None, data, options)) for data in calls]
    fees = [row["cost"] - (8 * 2.5e-6 + 1e-5) for rows in billed for row in rows]
    assert fees == pytest.approx((0.0, 0.0, 0.025, 0.025, 0.025, 0.025), abs=1e-12)

def test_streams_choice_limit() -> None:
    limit = 128
    choices: list[JsonValue] = [
        {"index": index, "message": {"content": "hi"}} for index in range(limit)
    ]
    mock = ModelResponse(choices=choices)
    result = completion(STREAM_MODEL, PROMPT, stream=True, mock_response=mock)
    chunks = list(stream_response(result))
    assert [choice.index for choice in chunks[0].choices] == list(range(limit))
    mock.choices.append(mock.choices[-1])
    with pytest.raises(ValueError, match=r"^mock_response exceeds choice limit$"):
        completion(STREAM_MODEL, PROMPT, stream=True, mock_response=mock)

@pytest.mark.parametrize(
    ("count", "size", "shape"),
    [
        (1, 16 * 1024 * 1024, None), (129, 2, None),
        (1, 16 * 1024 * 1024, "marker"), (1, 16 * 1024 * 1024, "chunk"),
    ],
)
def test_streams_mock_limits(live: Live, count: int, size: int, shape: str | None) -> None:
    mock = oversized_mock(count, size, shape)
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
