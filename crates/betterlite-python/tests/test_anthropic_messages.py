import asyncio
import inspect
from collections.abc import Coroutine, Mapping
from typing import Final, Protocol, TypeAlias, TypedDict

import pytest
from messages_server import (
    API_KEY_HEADER,
    BAD_KEY,
    GOOD_KEY,
    Answer as ReferenceAnswer,
    LITELLM_ANTHROPIC,
    LITELLM_ASYNC,
    LITELLM_ERRORS,
    LITELLM_MESSAGES,
    MESSAGES,
    MESSAGES_PATH,
    METADATA,
    MODEL,
    PROVIDER,
    RESPONSE,
    STATUS_UNAUTHORIZED,
    STOP_SEQUENCES,
    STREAM_BYTES,
    SYSTEM_BLOCKS,
    THINKING,
    TOOL_CHOICE,
    TOOLS,
    MessagesServer,
    recorded_header,
    reference_dict,
    reference_stream_async,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from betterlite._completion import arguments
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._endpoints.proxy import ProxyAuthProvider
from betterlite._messages.calls import payload_values
from betterlite._messages.stream import MessagesStream
from betterlite._native import NativeMessagesError
from betterlite.anthropic_interface.messages import acreate, create
from betterlite.exceptions import AuthenticationError
from betterlite.messages import anthropic_messages, anthropic_messages_handler

PROXY_HEADER: Final = "x-proxy-auth"
PROXY_VALUE: Final = "yes"
CLIENT_VALUE: Final = "driver"
FIRST: Final = 0
SECOND: Final = 1
MAX_TOKENS: Final = 2048
TIMEOUT_SECONDS: Final = 30
CONTAINER: Final[dict[str, JsonValue]] = {"skills": []}

Answer: TypeAlias = dict[str, JsonValue] | MessagesStream
OwnAnswer: TypeAlias = Answer | Coroutine[None, None, Answer]


class CommonCall(TypedDict):
    model: str
    messages: list[JsonValue]
    max_tokens: int
    api_base: str
    api_key: str


class ErrorPayload(TypedDict):
    type: str
    message: str
    status_code: int | None
    llm_provider: str | None
    model: str | None


class Defaulted(Protocol):
    @property
    def default(self) -> JsonValue: ...


ERROR_PAYLOAD: Final[TypeAdapter[ErrorPayload]] = TypeAdapter(ErrorPayload)


class FakeProxyAuth(ProxyAuthProvider):
    def __init__(self, headers: Mapping[str, str]) -> None:
        self.headers = headers

    @override
    def get_auth_headers(self) -> Mapping[str, str]:
        return self.headers


def common_call(server_url: str, key: str = GOOD_KEY) -> CommonCall:
    return CommonCall(
        model=MODEL, messages=MESSAGES, max_tokens=MAX_TOKENS, api_base=server_url, api_key=key,
    )


# a plain dict, because the reference protocols take **kwargs and reject a TypedDict unpack
def reference_call(server_url: str, key: str = GOOD_KEY) -> dict[str, JsonValue]:
    return {
        "model": MODEL, "messages": MESSAGES, "max_tokens": MAX_TOKENS,
        "api_base": server_url, "api_key": key,
    }


def signature_rows(signature: inspect.Signature) -> list[str]:
    rows: list[str] = []
    for parameter in signature.parameters.values():
        default: Defaulted = parameter
        rows.append(f"{parameter.name} {parameter.kind.name} {default.default!r}")
    return rows


def own_dict(result: OwnAnswer) -> dict[str, JsonValue]:
    match result:
        case dict() as answer:
            return answer
        case MessagesStream():
            raise AssertionError("the call answered a stream")
        case Coroutine():
            raise AssertionError("the call answered a coroutine")


def own_stream(result: OwnAnswer) -> MessagesStream:
    match result:
        case MessagesStream() as stream:
            return stream
        case dict() | Coroutine():
            raise AssertionError("the call answered no sync iterator")


async def awaited_plain(server_url: str, key: str = GOOD_KEY) -> ReferenceAnswer:
    call = reference_call(server_url, key)
    return await LITELLM_ASYNC.acreate(**call)


async def awaited_optional(server_url: str) -> ReferenceAnswer:
    call = reference_call(server_url)
    call.update({
        "container": CONTAINER, "metadata": METADATA, "stop_sequences": STOP_SEQUENCES,
        "system": SYSTEM_BLOCKS, "thinking": THINKING, "tool_choice": TOOL_CHOICE,
        "tools": TOOLS,
    })
    return await LITELLM_ASYNC.acreate(**call)


async def async_plain(server_url: str) -> tuple[dict[str, JsonValue], dict[str, JsonValue]]:
    ours = own_dict(await anthropic_messages(**common_call(server_url)))
    reference = reference_dict(await awaited_plain(server_url))
    return ours, reference


async def reference_stream_bytes(server_url: str) -> bytes:
    reference = await reference_stream_async(
        LITELLM_ASYNC.acreate(**reference_call(server_url), stream=True)
    )
    collected = bytearray()
    async for chunk in reference:
        match chunk:
            case bytes() as data:
                collected.extend(data)
            case str() as text:
                collected.extend(text.encode())
    return bytes(collected)


async def async_stream_bytes(server_url: str) -> tuple[bytes, bytes]:
    stream = await anthropic_messages(**common_call(server_url), stream=True)
    match stream:
        case MessagesStream() as ours:
            chunks = b"".join([chunk async for chunk in ours])
        case dict():
            raise AssertionError("the stream call answered a dict")
    return chunks, await reference_stream_bytes(server_url)


def test_signature_matches_litellm() -> None:
    assert signature_rows(inspect.signature(anthropic_messages)) == signature_rows(
        inspect.signature(LITELLM_MESSAGES.anthropic_messages)
    )
    assert signature_rows(inspect.signature(anthropic_messages_handler)) == signature_rows(
        inspect.signature(LITELLM_MESSAGES.anthropic_messages_handler)
    )
    assert signature_rows(inspect.signature(acreate)) == signature_rows(
        inspect.signature(LITELLM_ANTHROPIC.acreate)
    )
    assert signature_rows(inspect.signature(create)) == signature_rows(
        inspect.signature(LITELLM_ANTHROPIC.create)
    )


def test_plain_matches_litellm() -> None:
    with MessagesServer() as server:
        ours = own_dict(create(**common_call(server.url)))
        reference = reference_dict(asyncio.run(awaited_plain(server.url)))
        paths = [call["path"] for call in server.calls]
        bodies = [call["body"] for call in server.calls]
        key = recorded_header(server, FIRST, API_KEY_HEADER)
        reference_key = recorded_header(server, SECOND, API_KEY_HEADER)
    assert ours == reference == RESPONSE
    assert paths == [MESSAGES_PATH, MESSAGES_PATH]
    assert bodies[FIRST] == bodies[SECOND]
    assert bodies[FIRST]["model"] == MODEL
    assert bodies[FIRST]["messages"] == MESSAGES
    assert bodies[FIRST]["max_tokens"] == MAX_TOKENS
    assert bodies[FIRST]["stream"] is False
    assert "api_key" not in bodies[FIRST]
    assert "api_base" not in bodies[FIRST]
    assert key == reference_key == GOOD_KEY


def test_optional_matches_litellm() -> None:
    with MessagesServer() as server:
        ours = own_dict(
            create(
                **common_call(server.url),
                container=CONTAINER,
                metadata=METADATA,
                stop_sequences=STOP_SEQUENCES,
                system=SYSTEM_BLOCKS,
                thinking=THINKING,
                tool_choice=TOOL_CHOICE,
                tools=TOOLS,
            )
        )
        reference = reference_dict(asyncio.run(awaited_optional(server.url)))
        bodies = [call["body"] for call in server.calls]
    assert ours == reference == RESPONSE
    assert bodies[FIRST] == bodies[SECOND]
    assert bodies[FIRST]["container"] == CONTAINER
    assert bodies[FIRST]["metadata"] == METADATA
    assert bodies[FIRST]["stop_sequences"] == STOP_SEQUENCES
    assert bodies[FIRST]["system"] == SYSTEM_BLOCKS
    assert bodies[FIRST]["thinking"] == THINKING
    assert bodies[FIRST]["tool_choice"] == TOOL_CHOICE
    assert bodies[FIRST]["tools"] == TOOLS


def test_async_matches_litellm() -> None:
    with MessagesServer() as server:
        ours, reference = asyncio.run(async_plain(server.url))
        paths = [call["path"] for call in server.calls]
        bodies = [call["body"] for call in server.calls]
    assert ours == reference == RESPONSE
    assert paths == [MESSAGES_PATH, MESSAGES_PATH]
    assert bodies[FIRST] == bodies[SECOND]


def test_acreate_matches_litellm() -> None:
    with MessagesServer() as server:
        ours = own_dict(asyncio.run(acreate(**common_call(server.url))))
        reference = reference_dict(asyncio.run(awaited_plain(server.url)))
        bodies = [call["body"] for call in server.calls]
    assert ours == reference == RESPONSE
    assert bodies[FIRST] == bodies[SECOND]


def test_flag_returns_coroutine() -> None:
    with MessagesServer() as server:
        flagged = create(**common_call(server.url), is_async=True)
        match flagged:
            case Coroutine() as coroutine:
                ours = own_dict(asyncio.run(coroutine))
            case dict() | MessagesStream():
                raise AssertionError("is_async must answer a coroutine")
        reference = reference_dict(asyncio.run(awaited_plain(server.url)))
        bodies = [call["body"] for call in server.calls]
    assert ours == reference == RESPONSE
    assert bodies[FIRST] == bodies[SECOND]


def test_stream_matches_litellm() -> None:
    with MessagesServer() as server:
        stream = own_stream(create(**common_call(server.url), stream=True))
        ours = b"".join(list(stream))
        reference = asyncio.run(reference_stream_bytes(server.url))
        bodies = [call["body"] for call in server.calls]
    assert ours == reference == STREAM_BYTES
    assert ours.startswith(b"event: message_start\ndata: ")
    assert bodies[FIRST]["stream"] is True
    assert bodies[FIRST] == bodies[SECOND]


def test_stream_async_matches() -> None:
    with MessagesServer() as server:
        ours, reference = asyncio.run(async_stream_bytes(server.url))
        bodies = [call["body"] for call in server.calls]
    assert ours == reference == STREAM_BYTES
    assert ours.startswith(b"event: message_start\ndata: ")
    assert bodies[FIRST]["stream"] is True


def test_stream_close_after_end() -> None:
    with MessagesServer() as server:
        stream = own_stream(create(**common_call(server.url), stream=True))
        assert len(list(stream)) >= 1
        with pytest.raises(StopIteration):
            next(stream)
        stream.close()
        stream.close()
        with pytest.raises(StopIteration):
            next(stream)


def test_error_class_and_cause() -> None:
    with MessagesServer() as server:
        with pytest.raises(AuthenticationError) as ours:
            create(**common_call(server.url, BAD_KEY))
        with pytest.raises(LITELLM_ERRORS.AuthenticationError) as reference:
            asyncio.run(awaited_plain(server.url, BAD_KEY))
        paths = [call["path"] for call in server.calls]
    failure = ours.value
    assert failure.status_code == STATUS_UNAUTHORIZED
    assert type(failure).__name__ == type(reference.value).__name__ == "AuthenticationError"
    match failure.__cause__:
        case NativeMessagesError() as cause:
            payload = ERROR_PAYLOAD.validate_json(str(cause))
        case object():
            raise AssertionError("the failure has no native cause")
    assert payload["type"] == "AuthenticationError"
    assert payload["status_code"] == STATUS_UNAUTHORIZED
    assert payload["llm_provider"] == PROVIDER
    assert payload["model"] == MODEL
    assert paths == [MESSAGES_PATH, MESSAGES_PATH]


def test_client_is_refused() -> None:
    with MessagesServer() as server:
        with pytest.raises(UnsupportedCallArgument) as caught:
            create(**common_call(server.url), client=CLIENT_VALUE)
        calls = server.calls
    assert caught.value.argument == "client"
    assert calls == []


def test_internal_flags_are_dropped() -> None:
    values = payload_values(
        {"max_tokens": MAX_TOKENS, "messages": MESSAGES, "model": MODEL, "stream": False},
        {
            "_litellm_messages_presanitized": True,
            "is_async": False,
            "litellm_logging_obj": None,
            "timeout": TIMEOUT_SECONDS,
        },
    )
    match values["forwarded"]:
        case dict() as forwarded:
            assert "_litellm_messages_presanitized" not in forwarded
            assert "is_async" not in forwarded
            assert "litellm_logging_obj" not in forwarded
            assert forwarded["timeout"] == TIMEOUT_SECONDS
        case object():
            raise AssertionError("the payload carries no forwarded mapping")


def test_proxy_header_reaches() -> None:
    arguments.proxy_auth = FakeProxyAuth({PROXY_HEADER: PROXY_VALUE})
    try:
        with MessagesServer() as server:
            ours = own_dict(create(**common_call(server.url)))
            header = recorded_header(server, FIRST, PROXY_HEADER)
    finally:
        arguments.proxy_auth = None
    assert header == PROXY_VALUE
    assert ours == RESPONSE
