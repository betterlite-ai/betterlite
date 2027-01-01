import asyncio
import inspect
import json
import logging
from collections.abc import Awaitable, Mapping, Sequence
from pathlib import Path
from typing import Final, Protocol, TypedDict

import httpx
import pytest
from completion_server import (
    BAD_KEY,
    CHAT_PATH,
    CONTENT,
    GOOD_KEY,
    GOOD_MODEL,
    LITELLM,
    LITELLM_COUNTS,
    OPENAI,
    RATE_LIMITED_KEY,
    UNKNOWN_MODEL,
    CompletionRequest,
    CompletionServer,
    CountView,
    FakeAdapter,
    adapter_seam,
    config_seam,
    error_view,
    header_of,
    litellm_async_plain,
    litellm_plain,
    model_response,
    normalized,
    stream_response,
)
from pydantic import BaseModel, JsonValue, TypeAdapter

import betterlite
from betterlite import Router, _native
from betterlite._completion import arguments
from betterlite._completion.arguments import timeout_value
from betterlite._completion.completion import settle_outcome
from betterlite._completion.errors import EXCEPTION_TYPES, raise_native_error
from betterlite._completion.stream import CompletionOutcome
from betterlite.exceptions import (
    APIError,
    BadRequestError,
    ContextWindowExceededError,
    InternalServerError,
    RateLimitError,
    Timeout,
)
from betterlite.main import (
    UnknownNativeError,
    UnsupportedCallArgument,
    acompletion,
    acount_tokens,
    acreate,
    adapter_completion,
    check_valid_key,
    completion,
    completion_with_retries,
    config_completion,
    valid_model,
)
from betterlite.types.utils import Message, ModelResponse, ModelResponseStream

MESSAGES: Final[list[dict[str, JsonValue] | Message]] = [{"role": "user", "content": "hi"}]
COUNTED_MODEL: Final = "gpt-3.5-turbo"
TOKEN_MESSAGES: Final[list[dict[str, JsonValue]]] = [{"role": "user", "content": "hello world"}]
NATIVE_MESSAGE: Final = "provider said no"
NATIVE_PROVIDER: Final = "openai"
NATIVE_STATUS: Final = 400
REQUEST_ID: Final = "request-1"
RATE_LIMIT_STATUS: Final = 429
CONNECT_SECONDS: Final = 0.5
READ_SECONDS: Final = 1.5
PROXY_HEADER: Final = "x-proxy-auth"
PROXY_VALUE: Final = "yes"
BROKEN_PROXY_MESSAGE: Final = "Failed to get proxy auth headers: boom"
ALIASED_MODEL: Final = "gpt-4o-mini"
LOGGER_FN_WARNING: Final = "logger_fn is not called: the completion runs in Rust"
MOCK_ID: Final = "mock"
MOCK_CREATED: Final = 5
MOCK_CONTENT: Final = "mocked"
MOCK_TEXT: Final = "hello mock"
STREAM_MODEL: Final = "openai/gpt-4o"
SENTINEL: Final = "litellm.RateLimitError"
STREAM_OPTIONS: Final[list[dict[str, JsonValue] | None]] = [
    None, {}, {"include_usage": False}, {"include_usage": True},
]
PLAIN_ERROR_TEXT: Final = "plain bad"
TEAPOT_STATUS: Final = 418
TEAPOT_TEXT: Final = "teapot"
RATE_LIMIT_TEXT: Final = "slow"
NO_TIMEOUT: Final = 0.0
TIMEOUT_STATUS: Final = 408
OPENAI_API_ERROR: Final[type[BaseException]] = OPENAI.APIError(
    "probe", None, body=None
).__class__
ADAPTER_ID: Final = "values-adapter"
CONFIG_NAME: Final = "config.json"

class Answer(BaseModel):
    answer: str

class MockMessage(TypedDict):
    role: str
    content: str

class MockChoice(TypedDict):
    index: int
    finish_reason: str
    message: MockMessage

class MockUsage(TypedDict):
    prompt_tokens: int
    completion_tokens: int
    total_tokens: int

class MockResponseView(TypedDict):
    object: str
    model: str
    choices: list[MockChoice]
    usage: MockUsage

MOCK_RESPONSE_VIEW: Final[TypeAdapter[MockResponseView]] = TypeAdapter(MockResponseView)

class TeapotError(Exception):
    status_code: int = TEAPOT_STATUS
    text: str = TEAPOT_TEXT
    llm_provider: str = "custom"

class RatelimitedError(Exception):
    status_code: int = RATE_LIMIT_STATUS
    text: str = RATE_LIMIT_TEXT

class ProxyAuth:
    # ast-grep-ignore: no-one-line-functions
    def get_auth_headers(self) -> Mapping[str, str]:
        return {PROXY_HEADER: PROXY_VALUE}

class BrokenProxyAuth:
    # ast-grep-ignore: no-one-line-functions
    def get_auth_headers(self) -> Mapping[str, str]:
        raise ValueError("boom")

PROVIDER_CHARGES: Final[list[tuple[str, int, dict[str, JsonValue], float]]] = [
    ("claude-sonnet-4-6", 100, {"inference_geo": "us"}, 0.0003465),
    ("claude-opus-4-8", 100, {"speed": "fast"}, 0.00105),
    ("claude-opus-4-8", 100, {"speed": "fast", "inference_geo": "us"}, 0.001155),
    ("claude-sonnet-4-5", 8, {"server_tool_use": {"web_search_requests": 1}}, 0.010039),
    ("claude-sonnet-4-5", 8, {"server_tool_use": {"web_search_requests": 2}, "cost": 0.25}, 0.25),
]
MOCK_VALUES: Final[list[tuple[str | Exception, type[BaseException]]]] = [
    ("litellm.RateLimitError", RateLimitError),
    ("litellm.ContextWindowExceededError", ContextWindowExceededError),
    ("litellm.InternalServerError", InternalServerError),
    ("Exception: content_filter_policy", BadRequestError),
    ("Exception: mock_streaming_error", APIError),
    (ValueError(PLAIN_ERROR_TEXT), InternalServerError),
    (TeapotError("fake"), APIError),
    (RatelimitedError(RATE_LIMIT_TEXT), RateLimitError),
]

class DefaultView(Protocol):
    @property
    def default(self) -> JsonValue: ...


def parameter_rows(signature: inspect.Signature) -> list[tuple[str, str, str]]:
    rows: list[tuple[str, str, str]] = []
    for parameter in signature.parameters.values():
        default: DefaultView = parameter
        rows.append((parameter.name, parameter.kind.name, repr(default.default)))
    return rows


def native_payload(kind: str) -> str:
    payload: dict[str, JsonValue] = {
        "type": kind,
        "message": NATIVE_MESSAGE,
        "status_code": NATIVE_STATUS,
        "llm_provider": NATIVE_PROVIDER,
        "model": GOOD_MODEL,
        "body": {"error": {"message": NATIVE_MESSAGE}},
        "headers": {"x-request-id": REQUEST_ID},
        "num_retries": 0,
        "max_retries": 0,
    }
    return json.dumps(payload)


def native_cause(error: BaseException) -> _native.NativeError:
    cause = error.__cause__
    match cause:
        case _native.NativeError():
            return cause
        case object():
            raise AssertionError("the exception does not carry the native error as its cause")


async def awaited_responses(
    direct: Awaitable[CompletionOutcome],
    flagged: CompletionOutcome | Awaitable[CompletionOutcome],
    server_url: str,
) -> list[dict[str, JsonValue]]:
    direct_response = await direct
    flagged_response = await settle_outcome(flagged)
    awaited_response = await acompletion(
        model=GOOD_MODEL, messages=MESSAGES, api_base=server_url, api_key=GOOD_KEY,
    )
    return [
        model_response(direct_response).model_dump(),
        model_response(flagged_response).model_dump(),
        model_response(awaited_response).model_dump(),
    ]


def test_plain_matches_litellm() -> None:
    with CompletionServer() as server:
        response = model_response(
            completion(
                model=GOOD_MODEL, messages=MESSAGES, api_base=server.url, api_key=GOOD_KEY,
            )
        )
        ours_call = server.calls[-1]
        reference = litellm_plain(
            model=GOOD_MODEL, messages=MESSAGES, api_base=server.url, api_key=GOOD_KEY,
        )
    assert normalized(response.model_dump()) == normalized(reference)
    assert ours_call["path"] == CHAT_PATH
    assert ours_call["body"].get("model") == GOOD_MODEL
    assert header_of(ours_call, "Authorization") == f"Bearer {GOOD_KEY}"


def test_plain_missing_model() -> None:
    with pytest.raises(ValueError, match="model param not passed in") as ours_caught:
        completion(model=None, messages=MESSAGES)
    with pytest.raises(ValueError, match="model param not passed in") as reference_caught:
        LITELLM.completion(model=None, messages=MESSAGES)
    assert str(ours_caught.value) == str(reference_caught.value)


def test_signature_matches_litellm() -> None:
    assert parameter_rows(inspect.signature(completion)) == parameter_rows(
        inspect.signature(LITELLM.completion)
    )
    assert parameter_rows(inspect.signature(acompletion)) == parameter_rows(
        inspect.signature(LITELLM.acompletion)
    )
    assert not inspect.iscoroutinefunction(completion)
    assert not inspect.iscoroutinefunction(acreate)
    assert inspect.iscoroutinefunction(acompletion)


def test_coroutine_paths() -> None:
    with CompletionServer() as server:
        direct = acreate(
            model=GOOD_MODEL, messages=MESSAGES, api_base=server.url, api_key=GOOD_KEY,
        )
        assert inspect.isawaitable(direct)
        flagged = completion(
            model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
            api_key=GOOD_KEY, acompletion=True,
        )
        assert inspect.isawaitable(flagged)
        responses = asyncio.run(awaited_responses(direct, flagged, server.url))
        reference = asyncio.run(
            litellm_async_plain(
                model=GOOD_MODEL, messages=MESSAGES, api_base=server.url, api_key=GOOD_KEY,
            )
        )
    expected = normalized(reference)
    for response in responses:
        assert normalized(response) == expected


def assert_response_format_matches(
    server: CompletionServer, bodies: list[CompletionRequest]
) -> None:
    litellm_plain(
        model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
        api_key=GOOD_KEY, response_format=Answer,
    )
    expected = server.calls[-1]["body"].get("response_format")
    assert expected is not None
    for body in bodies:
        assert body.get("response_format") == expected


def test_python_values(caplog: pytest.LogCaptureFixture) -> None:
    with pytest.raises(UnsupportedCallArgument) as client_caught:
        completion(model=GOOD_MODEL, messages=MESSAGES, client=object())
    assert client_caught.value.argument == "client"
    with pytest.raises(UnsupportedCallArgument) as session_caught:
        completion(model=GOOD_MODEL, messages=MESSAGES, shared_session=object())
    assert session_caught.value.argument == "shared_session"
    timeout = httpx.Timeout(READ_SECONDS, connect=CONNECT_SECONDS)
    assert timeout_value(timeout) == {
        "connect": CONNECT_SECONDS, "read": READ_SECONDS,
        "write": READ_SECONDS, "pool": READ_SECONDS,
    }
    with CompletionServer() as server:
        with caplog.at_level(logging.WARNING, logger="LiteLLM"):
            logged = model_response(
                completion(
                    model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
                    api_key=GOOD_KEY, logger_fn=print,
                )
            )
        assert LOGGER_FN_WARNING in caplog.messages
        timed = model_response(
            completion(
                model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
                api_key=GOOD_KEY, timeout=timeout,
            )
        )
        formatted = model_response(
            completion(
                model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
                api_key=GOOD_KEY, response_format=Answer,
            )
        )
        assert_response_format_matches(server, [server.calls[-1]["body"]])
        message = Message(role="user", content="hi")
        message_dump = message.model_dump()
        message_values: list[dict[str, JsonValue] | Message] = [message]
        messaged = model_response(
            completion(
                model=GOOD_MODEL, messages=message_values, api_base=server.url,
                api_key=GOOD_KEY,
            )
        )
        sent = server.calls[-1]["body"].get("messages")
        assert sent is not None
        assert sent[0]["role"] == message_dump["role"]
        assert sent[0]["content"] == message_dump["content"]
        mock = ModelResponse(
            id=MOCK_ID, created=MOCK_CREATED, model=GOOD_MODEL,
            choices=[{"index": 0, "message": {"role": "assistant", "content": MOCK_CONTENT}}],
        )
        mocked = model_response(
            completion(model=GOOD_MODEL, messages=MESSAGES, mock_response=mock)
        )
        ignored_logging = model_response(
            completion(
                model=GOOD_MODEL, messages=MESSAGES, mock_response=MOCK_TEXT,
                litellm_logging_obj=object(),
            )
        )
    assert logged.choices[0].message.content == CONTENT
    assert timed.choices[0].message.content == CONTENT
    assert formatted.choices[0].message.content == CONTENT
    assert messaged.choices[0].message.content == CONTENT
    assert mocked.id == MOCK_ID
    assert mocked.created == MOCK_CREATED
    assert mocked.choices[0].message.content == MOCK_CONTENT
    assert ignored_logging.choices[0].message.content == MOCK_TEXT


def test_python_values_calls() -> None:
    # the class conversion sits in completion_from_arguments, so acreate and the retry loop share it
    with CompletionServer() as server:
        awaited = acreate(
            model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
            api_key=GOOD_KEY, response_format=Answer,
        )
        asyncio.run(settle_outcome(awaited))
        awaited_body = server.calls[-1]["body"]
        completion_with_retries(
            model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
            api_key=GOOD_KEY, response_format=Answer,
        )
        retried_body = server.calls[-1]["body"]
        assert_response_format_matches(server, [awaited_body, retried_body])


def test_python_values_entries(tmp_path: Path) -> None:
    # _json_values converts the class before config_completion and adapter_completion look at values
    adapter = FakeAdapter()
    with CompletionServer() as server:
        config_file = tmp_path / CONFIG_NAME
        config: dict[str, JsonValue] = {
            "model": GOOD_MODEL, "api_base": server.url, "api_key": GOOD_KEY,
        }
        config_file.write_text(json.dumps(config))
        with config_seam(config_file):
            configured = model_response(
                config_completion(messages=MESSAGES, response_format=Answer)
            )
        configured_body = server.calls[-1]["body"]
        with adapter_seam(adapter, ADAPTER_ID):
            adapted = model_response(
                adapter_completion(
                    adapter_id=ADAPTER_ID, model=GOOD_MODEL, messages=MESSAGES,
                    api_base=server.url, api_key=GOOD_KEY, response_format=Answer,
                )
            )
        adapter_body = server.calls[-1]["body"]
        assert_response_format_matches(server, [configured_body, adapter_body])
    assert configured.choices[0].message.content == CONTENT
    assert adapted.choices[0].message.content == CONTENT


def stream_mock(model: str | None = "custom") -> ModelResponseStream:
    choices: list[JsonValue] = [{"delta": {"content": SENTINEL}}]
    return ModelResponseStream(
        model=model, id=MOCK_ID, created=MOCK_CREATED, choices=choices,
    )


class SerializedChunk(Protocol):
    created: int
    _hidden_params: dict[str, JsonValue]

    def model_dump_json(self, *, exclude_none: bool) -> str: ...


def check_stream_mock(
    chunks: Sequence[SerializedChunk], options: dict[str, JsonValue] | None,
) -> None:
    created = chunks[0].created
    assert created != MOCK_CREATED
    common: dict[str, JsonValue] = {
        "id": MOCK_ID, "model": GOOD_MODEL, "created": created, "object": "chat.completion.chunk",
    }
    delta: dict[str, JsonValue] = {"role": "assistant", "content": SENTINEL}
    expected: list[dict[str, JsonValue]] = [
        {**common, "choices": [{"index": 0, "delta": delta}]},
        {**common, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
    ]
    if options == {"include_usage": True}:
        usage: dict[str, JsonValue] = {
            "prompt_tokens": 8, "completion_tokens": 7, "total_tokens": 15,
            "completion_tokens_details": {"reasoning_tokens": 0, "text_tokens": 7},
            "cost": 0.00009,
        }
        expected.append({**common, "choices": [{"index": 0, "delta": {}}], "usage": usage})
    actual = [
        arguments.JSON.validate_json(chunk.model_dump_json(exclude_none=True))
        for chunk in chunks
    ]
    assert actual == expected


async def async_mock_chunks(
    mock: ModelResponseStream, options: dict[str, JsonValue] | None,
    *, merge: bool = False, model: str = STREAM_MODEL,
) -> list[ModelResponseStream]:
    result = await acompletion(
        model, MESSAGES, stream=True, mock_response=mock, stream_options=options,
        merge_reasoning_content_in_choices=merge,
    )
    return [chunk async for chunk in stream_response(result)]


@pytest.mark.parametrize("options", STREAM_OPTIONS)
def test_mock_stream(options: dict[str, JsonValue] | None) -> None:
    mock = stream_mock()
    result = completion(
        STREAM_MODEL, MESSAGES, stream=True, mock_response=mock, stream_options=options,
    )
    check_stream_mock(list(stream_response(result)), options)
    check_stream_mock(asyncio.run(async_mock_chunks(mock, options)), options)


def test_mock_stream_string_error() -> None:
    with pytest.raises(RateLimitError) as caught:
        completion(STREAM_MODEL, MESSAGES, stream=True, mock_response=SENTINEL)
    assert caught.value.status_code == RATE_LIMIT_STATUS
    with pytest.raises(RateLimitError):
        asyncio.run(acompletion(STREAM_MODEL, MESSAGES, stream=True, mock_response=SENTINEL))


def mock_dict_replies(
    data: dict[str, JsonValue], *, stream: bool,
) -> tuple[ModelResponse, ModelResponse]:
    sync = completion(STREAM_MODEL, MESSAGES, stream=stream, mock_response=data)
    call = acompletion(STREAM_MODEL, MESSAGES, stream=stream, mock_response=data)
    return model_response(sync), model_response(asyncio.run(call))


def test_mock_chunk_dictionary() -> None:
    mock = stream_mock()
    data = mock.model_dump(exclude_none=True)
    for chunks in mock_sequences(mock):
        check_stream_mock(chunks, None)
    for reply in mock_dict_replies(data, stream=True):
        assert reply.object == "chat.completion"
        assert reply.model == "custom"
        assert reply.id == MOCK_ID
        assert reply.created == MOCK_CREATED
        assert reply.choices[0].get("delta") == {"content": SENTINEL}


def test_mock_dict_no_model() -> None:
    choices: list[JsonValue] = [{"delta": {"content": "hi"}}]
    data = ModelResponseStream(choices=choices).model_dump()
    assert "model" not in data
    replies = mock_dict_replies(data, stream=True)
    assert [reply.model for reply in replies] == [None, None]
    expected = {
        "content": "hi", "role": None, "function_call": None, "tool_calls": None, "audio": None,
    }
    assert [reply.choices[0].get("delta") for reply in replies] == [expected, expected]


@pytest.mark.parametrize("nullable", [False, True])
def test_mock_dict_defaults(*, nullable: bool) -> None:
    marker: dict[str, JsonValue] = {"model_response_stream": {"choices": []}}
    if nullable:
        marker = {"model_response_stream": {}, "object": None}
    for reply in mock_dict_replies(marker, stream=True):
        assert reply.object == "chat.completion"
        assert reply.get("model_response_stream") == marker["model_response_stream"]
    data: dict[str, JsonValue] = {"object": "chat.completion.chunk"}
    for reply in mock_dict_replies(data, stream=True):
        (choice,) = reply.choices
        assert choice.message.role == "assistant"
        assert choice.finish_reason == "stop"
        assert choice.index == 0
    data.update(
        choices=[{"message": {"content": "hello"}}], usage=None,
        provider_specific_fields={"region": "west"},
    )
    for reply in mock_dict_replies(data, stream=True):
        assert reply.choices[0].message.role == "assistant"
        assert reply.choices[0].message.content == "hello"
        assert reply.get("usage") is None
        assert reply.get("provider_specific_fields") == {"region": "west"}


def nonstream_replies(choices: list[JsonValue]) -> tuple[ModelResponse, ModelResponse]:
    data: dict[str, JsonValue] = {
        "object": "chat.completion.chunk", "model": "custom", "choices": choices,
    }
    replies = mock_dict_replies(data, stream=False)
    assert all(reply.model == "custom" for reply in replies)
    assert all(reply.object == "chat.completion" for reply in replies)
    return replies


@pytest.mark.parametrize("count", [0, 129])
def test_mock_dict_nonstream(count: int) -> None:
    choices: list[JsonValue] = [
        {"index": index, "message": {"role": "assistant", "content": "reply"}}
        for index in range(count)
    ]
    for reply in nonstream_replies(choices):
        assert [choice.index for choice in reply.choices] == list(range(count))

def test_mock_dict_native_finish() -> None:
    choices: list[JsonValue] = [{
        "index": 0, "finish_reason": "end_turn",
        "message": {"role": "assistant", "content": "done"},
    }]
    for reply in nonstream_replies(choices):
        (choice,) = reply.choices
        assert choice.message.content == "done"
        assert choice.finish_reason == "stop"
        assert choice.get("provider_specific_fields") == {"native_finish_reason": "end_turn"}

def mock_sequences(
    mock: ModelResponseStream, options: dict[str, JsonValue] | None = None,
    *, model: str = STREAM_MODEL,
) -> tuple[list[ModelResponseStream], list[ModelResponseStream]]:
    result = completion(
        model, MESSAGES, stream=True, mock_response=mock, stream_options=options,
    )
    return list(stream_response(result)), asyncio.run(async_mock_chunks(mock, options, model=model))

def test_mock_empty_stream() -> None:
    for finish, closing in mock_sequences(ModelResponseStream(), {"include_usage": True}):
        assert finish.choices[0].finish_reason == "stop"
        assert "usage" not in closing.model_dump(exclude_none=True)
        assert closing.choices[0].delta.model_dump(exclude_none=True) == {}
        assert closing.choices[0].finish_reason is None

def test_mock_finish_only() -> None:
    choices: list[JsonValue] = [{"delta": {}, "finish_reason": "length"}]
    for chunks in mock_sequences(ModelResponseStream(choices=choices)):
        (finish,) = chunks
        assert finish.choices[0].finish_reason == "length"
        assert finish.choices[0].delta.model_dump(exclude_none=True) == {}

def test_mock_multiple_choices() -> None:
    choices: list[JsonValue] = [
        {"index": 0, "delta": {"content": "first"}},
        {"index": 1, "delta": {"content": "second"}},
    ]
    for chunks in mock_sequences(ModelResponseStream(choices=choices)):
        initial, finish = chunks
        first, second = initial.choices
        assert first.delta.role == "assistant"
        assert second.delta.role is None
        assert [first.delta.content, second.delta.content] == ["first", "second"]
        assert finish.choices[0].finish_reason == "stop"

@pytest.mark.parametrize("merge", [True, False])
def test_mock_reasoning(*, merge: bool) -> None:
    choices: list[JsonValue] = [{"delta": {"reasoning_content": "think"}}]
    mock = ModelResponseStream(choices=choices)
    result = completion(
        STREAM_MODEL, MESSAGES, stream=True, mock_response=mock,
        merge_reasoning_content_in_choices=merge,
    )
    asynchronous = asyncio.run(async_mock_chunks(mock, None, merge=merge))
    for initial, finish in (list(stream_response(result)), asynchronous):
        expected = {"content": "<think>think"} if merge else {"reasoning_content": "think"}
        delta = initial.choices[0].delta.model_dump(exclude_none=True)
        assert delta == {"role": "assistant", **expected}
        assert finish.choices[0].finish_reason == "stop"

def test_mock_reasoning_language() -> None:
    choices: list[JsonValue] = [{"delta": {"reasoning_content": "你好世界"}}]
    mock = ModelResponseStream(choices=choices)
    for chunks in mock_sequences(mock, {"include_usage": True}):
        counts = arguments.JSON_OBJECT.validate_python(chunks[-1].model_dump()["usage"])
        assert counts["completion_tokens_details"] == {"reasoning_tokens": 5, "text_tokens": 0}
        assert [counts["prompt_tokens"], counts["completion_tokens"], counts["total_tokens"]] == [
            8, 5, 13,
        ]

@pytest.mark.parametrize("reported", [True, False])
def test_mock_provider_model(*, reported: bool) -> None:
    model = "claude-3-5-sonnet-20241022"
    selected = f"anthropic/{model}"
    options: dict[str, JsonValue] = {"include_usage": True}
    mock = stream_mock()
    if reported:
        mock["usage"] = {"prompt_tokens": 21, "completion_tokens": 13, "total_tokens": 34}
    result = completion(selected, MESSAGES, stream=True, mock_response=mock, stream_options=options)
    asynchronous = asyncio.run(async_mock_chunks(mock, options, model=selected))
    for chunks in (list(stream_response(result)), asynchronous):
        initial = selected if reported else model
        assert [chunk.model for chunk in chunks] == [initial, selected, selected]
        assert all(chunk.id == MOCK_ID for chunk in chunks)
        usage = arguments.JSON_OBJECT.validate_python(chunks[-1].model_dump()["usage"])
        expected = [21, 7, 28] if reported else [8, 7, 15]
        tokens = [usage["prompt_tokens"], usage["completion_tokens"], usage["total_tokens"]]
        assert tokens == expected

def test_mock_served_tier() -> None:
    items: list[JsonValue] = [{"type": "reasoning", "id": "a"}]
    choices: list[JsonValue] = [{"delta": {"reasoning_items": items, "content": "hello"}}]
    mock = ModelResponseStream(choices=choices, service_tier="priority")
    for initial, finish, usage in mock_sequences(mock, {"include_usage": True}):
        assert initial.choices[0].delta.reasoning_items == items
        assert initial.get("service_tier") == "priority"
        assert finish.get("service_tier") is None
        assert usage.get("service_tier") == "priority"
        counts = arguments.JSON_OBJECT.validate_python(usage.model_dump()["usage"])
        assert counts["cost"] == pytest.approx(0.000051)

@pytest.mark.parametrize(
    ("model", "tier", "details", "cost"),
    [
        (STREAM_MODEL, "priority", {"cached_tokens": 80}, 0.000272),
        ("anthropic/claude-sonnet-4-5", None, {
            "cache_write_tokens": 80,
            "cache_creation_token_details": {"ephemeral_1h_input_tokens": 80},
        }, 0.000555),
        ("anthropic/claude-sonnet-4-5", None, {
            "cache_write_tokens": 80,
            "cache_creation_token_details": {
                "ephemeral_5m_input_tokens": 40, "ephemeral_1h_input_tokens": 40,
            },
        }, 0.000465),
        ("openai/gpt-audio", None, {
            "text_tokens": 60, "audio_tokens": 40, "cached_tokens": 20,
            "cached_tokens_details": {"audio_tokens": 20},
        }, 0.00085),
    ],
)
def test_mock_cache_breakdown(
    model: str, tier: str | None, details: dict[str, JsonValue], cost: float,
) -> None:
    choices: list[JsonValue] = [{"delta": {"content": "hi"}}]
    mock = ModelResponseStream(
        choices=choices, service_tier=tier, usage={
            "prompt_tokens": 100, "completion_tokens": 1, "total_tokens": 101,
            "prompt_tokens_details": details,
        },
    )
    for chunks in mock_sequences(mock, {"include_usage": True}, model=model):
        closing = chunks[-1].model_dump(exclude_none=True)
        usage = arguments.JSON_OBJECT.validate_python(closing["usage"])
        prompt = arguments.JSON_OBJECT.validate_python(usage["prompt_tokens_details"])
        assert {key: prompt[key] for key in details} == details
        assert usage["cost"] == pytest.approx(cost)

@pytest.mark.parametrize(("served", "cost"), [(None, 0.000153), ("default", 0.00009)])
def test_mock_requested_tier(served: str | None, cost: float) -> None:
    mock = stream_mock()
    if served is not None:
        mock["service_tier"] = served
    options: dict[str, JsonValue] = {"include_usage": True}
    result = completion(
        STREAM_MODEL, MESSAGES, stream=True, mock_response=mock, stream_options=options,
        service_tier="priority",
    )
    _, _, closing = stream_response(result)
    usage = arguments.JSON_OBJECT.validate_python(closing.model_dump()["usage"])
    assert usage["cost"] == pytest.approx(cost)

@pytest.mark.parametrize(
    ("model", "reported", "prompt", "cost"),
    [
        ("mistral/mistral-small-latest", None, 100, 0.0000156),
        ("openai/gpt-5.4", None, 300_000, 1.5000225),
        (STREAM_MODEL, "gpt-4o-mini", 100, 0.0000156),
        (STREAM_MODEL, "custom", 100, 0.00026),
        ("dashscope/qwen-flash", None, 100, 0.0000054),
    ],
)
def test_mock_catalog_cost(model: str, reported: str | None, prompt: int, cost: float) -> None:
    mock = stream_mock(reported)
    mock["usage"] = {"prompt_tokens": prompt, "completion_tokens": 1, "total_tokens": prompt + 1}
    chunks = asyncio.run(async_mock_chunks(mock, {"include_usage": True}, model=model))
    usage = arguments.JSON_OBJECT.validate_python(chunks[-1].model_dump()["usage"])
    assert usage["cost"] == pytest.approx(cost)

@pytest.mark.parametrize(
    ("model", "kind", "cost"),
    [
        ("dashscope/qwen-plus-2025-07-14", "reasoning_tokens", 0.0000744),
        (STREAM_MODEL, "audio_tokens", 0.00035),
    ],
)
def test_mock_output_cost(model: str, kind: str, cost: float) -> None:
    mock = stream_mock(None)
    expected: dict[str, JsonValue] = {kind: 8, "text_tokens": 2}
    mock["usage"] = {
        "prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110,
        "completion_tokens_details": expected,
    }
    chunks = asyncio.run(async_mock_chunks(mock, {"include_usage": True}, model=model))
    closing = chunks[-1].model_dump(exclude_none=True)
    counts = arguments.JSON_OBJECT.validate_python(closing["usage"])
    details = arguments.JSON_OBJECT.validate_python(counts["completion_tokens_details"])
    assert {key: details[key] for key in expected} == expected
    assert counts["cost"] == pytest.approx(cost)

@pytest.mark.parametrize(("model", "tokens", "extra", "price"), PROVIDER_CHARGES)
def test_mock_provider_charges(
    model: str, tokens: int, extra: dict[str, JsonValue], price: float,
) -> None:
    choices: list[JsonValue] = [{"delta": {"content": "hi"}}]
    usage: dict[str, JsonValue] = {"prompt_tokens": tokens, "completion_tokens": 1, **extra}
    mock = ModelResponseStream(choices=choices, usage=usage)
    for _, _, closing in mock_sequences(mock, {"include_usage": True}, model=f"anthropic/{model}"):
        counts = arguments.JSON_OBJECT.validate_python(closing.model_dump()["usage"])
        assert [counts["prompt_tokens"], counts["completion_tokens"]] == [tokens, 1]
        assert counts["cost"] == pytest.approx(price)

async def rated_cost(
    *, sync: bool, rates: tuple[float | None, float | None] = (None, None), router: bool = False,
    reported: str | None = None,
) -> JsonValue:
    choices: list[JsonValue] = [{"delta": {"content": "hi"}}]
    mock = ModelResponseStream(choices=choices, model=reported)
    options: dict[str, JsonValue] = {"include_usage": True}
    info: dict[str, JsonValue] = {"id": "isolated", "input_cost_per_token": 0.3}
    info["output_cost_per_token"] = 0.4
    deployment: dict[str, JsonValue] = {"model_name": "isolated", "model_info": info}
    deployment["litellm_params"] = {"model": STREAM_MODEL}
    if router:
        routed = Router(model_list=[deployment], num_retries=0).completion(
            "isolated", MESSAGES, stream=True, mock_response=mock, stream_options=options,
        )
        chunks = list(stream_response(routed))
    elif sync:
        result = completion(
            STREAM_MODEL, MESSAGES, stream=True, mock_response=mock, stream_options=options,
            input_cost_per_token=rates[0], output_cost_per_token=rates[1],
        )
        chunks = list(stream_response(result))
    else:
        response = await acompletion(
            STREAM_MODEL, MESSAGES, stream=True, mock_response=mock, stream_options=options,
            input_cost_per_token=rates[0], output_cost_per_token=rates[1],
        )
        chunks = [chunk async for chunk in stream_response(response)]
    return arguments.JSON_OBJECT.validate_python(chunks[-1].model_dump()["usage"])["cost"]

def test_mock_timeout_alias() -> None:
    # The read phase is valid. Even if the connect sleep fails, the pair has registered.
    delay = httpx.Timeout(NO_TIMEOUT, connect=-1.0)
    with pytest.raises(ValueError, match="sleep"):
        completion(
            "openai/priced-base", MESSAGES, timeout=delay, mock_timeout=True,
            input_cost_per_token=0.1, output_cost_per_token=0.2,
        )
    for sync in (True, False):
        price = asyncio.run(rated_cost(sync=sync, reported="alias/priced-base"))
        assert price == pytest.approx(1.0)

def test_mock_token_rates() -> None:
    # litellm.model_cost keeps registrations for the process, so the catalog pair goes back
    try:
        assert asyncio.run(rated_cost(sync=True)) == pytest.approx(0.00003)
        assert asyncio.run(rated_cost(sync=True, rates=(0.1, 0.2))) == pytest.approx(1.0)
        assert asyncio.run(rated_cost(sync=False)) == pytest.approx(1.0)
        assert asyncio.run(rated_cost(sync=True, reported="custom")) == pytest.approx(1.0)
        assert asyncio.run(rated_cost(sync=False, rates=(0.5, None))) == pytest.approx(1.0)
        assert asyncio.run(rated_cost(sync=True, rates=(None, 0.5))) == pytest.approx(1.0)
        assert asyncio.run(rated_cost(sync=True, router=True)) == pytest.approx(2.8)
        assert asyncio.run(rated_cost(sync=False)) == pytest.approx(1.0)
    finally:
        asyncio.run(rated_cost(sync=True, rates=(2.5e-6, 1e-5)))
    assert asyncio.run(rated_cost(sync=False)) == pytest.approx(0.00003)

def test_mock_metadata_and_cost() -> None:
    mock = ModelResponseStream(
        choices=[], provider_specific_fields={"region": "a"},
        usage={"prompt_tokens": 21, "completion_tokens": 13, "total_tokens": 34, "cost": 0.25},
    )
    for initial, finish, usage in mock_sequences(mock, {"include_usage": True}):
        assert initial.provider_specific_fields == {"region": "a"}
        assert initial.get("region") == "a"
        assert initial.get("usage") is None
        assert finish.choices[0].finish_reason == "stop"
        counts = arguments.JSON_OBJECT.validate_python(usage.model_dump()["usage"])
        assert counts["cost"] == pytest.approx(0.25)

def test_mock_errors_match_litellm() -> None:
    for value, expected in MOCK_VALUES:
        with pytest.raises(expected) as ours_caught:
            model_response(
                completion(model=GOOD_MODEL, messages=MESSAGES, mock_response=value)
            )
        with pytest.raises(OPENAI_API_ERROR) as reference_caught:
            litellm_plain(model=GOOD_MODEL, messages=MESSAGES, mock_response=value)
        assert error_view(ours_caught.value) == error_view(reference_caught.value)

def test_mock_raises_supplied() -> None:
    ours_error = APIError(
        status_code=TEAPOT_STATUS, message=TEAPOT_TEXT, llm_provider=NATIVE_PROVIDER,
        model=GOOD_MODEL,
    )
    with pytest.raises(APIError) as ours_caught:
        completion(model=GOOD_MODEL, messages=MESSAGES, mock_response=ours_error)
    assert ours_caught.value is ours_error
    openai_error = OPENAI.APIError("boom", None, body=None)
    with pytest.raises(openai_error.__class__) as supplied_caught:
        completion(model=GOOD_MODEL, messages=MESSAGES, mock_response=openai_error)
    assert supplied_caught.value is openai_error

def test_mock_text_matches_litellm() -> None:
    # LiteLLM's mock answer has no provider_specific_fields; the native answer always writes it
    ours = MOCK_RESPONSE_VIEW.validate_python(
        model_response(
            completion(model=GOOD_MODEL, messages=MESSAGES, mock_response=MOCK_TEXT)
        ).model_dump()
    )
    reference = MOCK_RESPONSE_VIEW.validate_python(
        litellm_plain(model=GOOD_MODEL, messages=MESSAGES, mock_response=MOCK_TEXT)
    )
    assert ours["object"] == reference["object"]
    assert ours["model"] == reference["model"]
    assert ours["usage"] == reference["usage"]
    ours_rows = [
        (choice["index"], choice["finish_reason"], choice["message"]["role"],
         choice["message"]["content"])
        for choice in ours["choices"]
    ]
    reference_rows = [
        (choice["index"], choice["finish_reason"], choice["message"]["role"],
         choice["message"]["content"])
        for choice in reference["choices"]
    ]
    assert ours_rows == reference_rows

def test_mock_timeout_matches() -> None:
    with pytest.raises(Timeout) as ours_caught:
        completion(
            model=GOOD_MODEL, messages=MESSAGES, mock_timeout=True, timeout=NO_TIMEOUT
        )
    with pytest.raises(OPENAI_API_ERROR) as reference_caught:
        litellm_plain(
            model=GOOD_MODEL, messages=MESSAGES, mock_timeout=True, timeout=NO_TIMEOUT
        )
    assert error_view(ours_caught.value) == error_view(reference_caught.value)

def test_mock_timeout_async() -> None:
    pending = completion(
        model=GOOD_MODEL, messages=MESSAGES, mock_timeout=True, timeout=NO_TIMEOUT,
        acompletion=True,
    )
    assert inspect.isawaitable(pending)
    with pytest.raises(Timeout) as caught:
        asyncio.run(settle_outcome(pending))
    assert caught.value.status_code == TIMEOUT_STATUS

def plain_response(server: CompletionServer) -> ModelResponse:
    return model_response(
        completion(
            model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
            api_key=GOOD_KEY,
        )
    )

def test_settings_take_effect(caplog: pytest.LogCaptureFixture) -> None:
    with CompletionServer() as server:
        arguments.proxy_auth = ProxyAuth()
        try:
            proxied_settings = arguments.settings_snapshot()
            assert proxied_settings["proxy_headers"] == {PROXY_HEADER: PROXY_VALUE}
            proxied = plain_response(server)
            arguments.proxy_auth = BrokenProxyAuth()
            with caplog.at_level(logging.WARNING, logger="LiteLLM"):
                broken_settings = arguments.settings_snapshot()
                broken = plain_response(server)
            assert BROKEN_PROXY_MESSAGE in caplog.messages
            assert "proxy_headers" not in broken_settings
        finally:
            arguments.proxy_auth = None
        betterlite.model_alias_map = {GOOD_MODEL: ALIASED_MODEL}
        try:
            aliased = plain_response(server)
            aliased_call = server.calls[-1]
            assert aliased_call["body"].get("model") == ALIASED_MODEL
            assert aliased.model == ALIASED_MODEL
        finally:
            betterlite.model_alias_map = {}
    assert proxied.choices[0].message.content == CONTENT
    assert broken.choices[0].message.content == CONTENT


def test_errors_each_native_type() -> None:
    for kind, expected in EXCEPTION_TYPES.items():
        native = _native.NativeError(native_payload(kind))
        with pytest.raises(expected) as caught:
            raise_native_error(native)
        assert caught.type is expected
        assert caught.value.__cause__ is native


def test_errors_native_fields() -> None:
    with pytest.raises(RateLimitError) as rate_limited_caught:
        raise_native_error(_native.NativeError(native_payload("RateLimitError")))
    assert rate_limited_caught.value.message == f"litellm.RateLimitError: {NATIVE_MESSAGE}"
    assert rate_limited_caught.value.status_code == RATE_LIMIT_STATUS
    assert rate_limited_caught.value.llm_provider == NATIVE_PROVIDER
    assert rate_limited_caught.value.model == GOOD_MODEL
    with pytest.raises(BadRequestError) as bad_request_caught:
        raise_native_error(_native.NativeError(native_payload("BadRequestError")))
    assert bad_request_caught.value.message == f"litellm.BadRequestError: {NATIVE_MESSAGE}"
    assert bad_request_caught.value.status_code == NATIVE_STATUS
    assert bad_request_caught.value.model == GOOD_MODEL


def test_errors_unknown_type() -> None:
    payload_text = native_payload("MysteryError")
    native = _native.NativeError(payload_text)
    with pytest.raises(UnknownNativeError) as caught:
        raise_native_error(native)
    assert caught.value.payload == payload_text
    assert caught.value.__cause__ is native


def test_errors_provider_status() -> None:
    with CompletionServer() as server, pytest.raises(RateLimitError) as caught:
        completion(
            model=GOOD_MODEL, messages=MESSAGES, api_base=server.url,
            api_key=RATE_LIMITED_KEY,
        )
    error = caught.value
    assert error.status_code == RATE_LIMIT_STATUS
    assert "RateLimitError" in str(native_cause(error))


def test_probe_key_and_model(monkeypatch: pytest.MonkeyPatch) -> None:
    with CompletionServer() as server:
        monkeypatch.setenv("OPENAI_API_BASE", server.url)
        monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
        assert check_valid_key(GOOD_MODEL, GOOD_KEY)
        assert not check_valid_key(GOOD_MODEL, BAD_KEY)
        valid_model(GOOD_MODEL)
        with pytest.raises(BadRequestError) as caught:
            valid_model(UNKNOWN_MODEL)
    assert caught.value.status_code == NATIVE_STATUS
    assert caught.value.model == UNKNOWN_MODEL


async def counted_reference(server_url: str) -> CountView:
    return await LITELLM_COUNTS.acount_tokens(
        model=COUNTED_MODEL, messages=TOKEN_MESSAGES, api_base=server_url, api_key=GOOD_KEY,
    )


def test_probe_token_count() -> None:
    with CompletionServer() as server:
        ours = asyncio.run(acount_tokens(model=COUNTED_MODEL, messages=TOKEN_MESSAGES))
        reference = asyncio.run(counted_reference(server.url))
    assert ours.total_tokens == reference.total_tokens
    assert ours.request_model == reference.request_model
    assert ours.model_used == reference.model_used
    assert ours.tokenizer_type == reference.tokenizer_type
