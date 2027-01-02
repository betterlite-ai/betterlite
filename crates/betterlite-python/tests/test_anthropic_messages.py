import asyncio
import importlib
import inspect
from collections.abc import Coroutine, Mapping, Sequence
from types import ModuleType
from typing import Final, Literal, Protocol, TypeAlias, TypedDict

import pytest
from messages_server import (
    API_KEY_HEADER,
    BAD_KEY,
    GOOD_KEY,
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
from messages_server import (
    Answer as ReferenceAnswer,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import Unpack, override

import betterlite
from betterlite._completion import arguments
from betterlite._completion.errors import UnsupportedCallArgument
from betterlite._endpoints.proxy import ProxyAuthProvider
from betterlite._messages.calls import payload_values
from betterlite._messages.stream import MessagesStream
from betterlite._native import NativeMessagesError
from betterlite.anthropic_interface.messages import acreate, create
from betterlite.exceptions import AuthenticationError, Timeout
from betterlite.messages import anthropic_messages, anthropic_messages_handler
from betterlite.types.integrations.anthropic_cache_control_hook import CacheControlInjectionPoint

PROXY_HEADER: Final = "x-proxy-auth"
PROXY_VALUE: Final = "yes"
CLIENT_VALUE: Final = "driver"
PROVIDER_HEADER: Final = "x-org"
CALLER_HANDLE: Final = "caller"
PROVIDER_HANDLE: Final = "provider"
REASONING_AUTO_SUMMARY: Final = "LITELLM_REASONING_AUTO_SUMMARY"
LATE_SECONDS: Final = 0.5
SHORT_TIMEOUT_TEXT: Final = "0.1"
SHORT_TIMEOUT_SECONDS: Final = 0.1
STATUS_TIMEOUT: Final = 408
FIRST: Final = 0
SECOND: Final = 1
THIRD: Final = 2
FOURTH: Final = 3
FIFTH: Final = 4
SIXTH: Final = 5
MAX_TOKENS: Final = 2048
TIMEOUT_SECONDS: Final = 30
CONTAINER: Final[dict[str, JsonValue]] = {"skills": []}
USER_POINTS: Final[list[JsonValue]] = [{"location": "message", "role": "user"}]
LITELLM: ModuleType = importlib.import_module("litellm")
BETTERLITE: ModuleType = betterlite

Answer: TypeAlias = dict[str, JsonValue] | MessagesStream
OwnAnswer: TypeAlias = Answer | Coroutine[None, None, Answer]
CacheEntry: TypeAlias = Literal["create", "acreate"]


class CommonCall(TypedDict):
    model: str
    messages: list[JsonValue]
    max_tokens: int
    api_base: str
    api_key: str


class CacheOptions(TypedDict, total=False):
    cache_control_injection_points: Sequence[CacheControlInjectionPoint | JsonValue]
    enable_prompt_caching: bool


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
FORWARDED: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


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


def error_payload(cause: BaseException | None) -> ErrorPayload:
    match cause:
        case NativeMessagesError() as native:
            return ERROR_PAYLOAD.validate_json(str(native))
        case object():
            raise AssertionError("the failure has no native cause")


def flagged_answer(server_url: str) -> Answer:
    flagged = create(**common_call(server_url), is_async=True)
    match flagged:
        case Coroutine() as coroutine:
            return asyncio.run(coroutine)
        case object():
            raise AssertionError("is_async must answer a coroutine")


async def awaited_plain(server_url: str, key: str = GOOD_KEY) -> ReferenceAnswer:
    call = reference_call(server_url, key)
    return await LITELLM_ASYNC.acreate(**call)


async def awaited_optional(server_url: str) -> ReferenceAnswer:
    call = reference_call(server_url)
    call.update({
        "container": CONTAINER, "metadata": METADATA, "stop_sequences": STOP_SEQUENCES,
        "system": SYSTEM_BLOCKS, "thinking": THINKING, "tool_choice": TOOL_CHOICE, "tools": TOOLS,
    })
    return await LITELLM_ASYNC.acreate(**call)


async def awaited_provider_header(
    server_url: str,
    header: JsonValue,
    extra_headers: dict[str, JsonValue] | None = None,
) -> ReferenceAnswer:
    call = reference_call(server_url)
    call["provider_specific_header"] = header
    if extra_headers is not None:
        call["extra_headers"] = extra_headers
    return await LITELLM_ASYNC.acreate(**call)


async def awaited_thinking(server_url: str) -> ReferenceAnswer:
    call = reference_call(server_url)
    call["thinking"] = THINKING
    return await LITELLM_ASYNC.acreate(**call)


def header_pair(server: MessagesServer, index: int) -> tuple[str | None, str | None]:
    ours = recorded_header(server, index, PROVIDER_HEADER)
    return (ours, recorded_header(server, index + 1, PROVIDER_HEADER))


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
    ours = own_stream(await anthropic_messages(**common_call(server_url), stream=True))
    chunks = b"".join([chunk async for chunk in ours])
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


def cache_globals(
    monkeypatch: pytest.MonkeyPatch, *, enabled: bool, ttl: str | None = None
) -> None:
    for module in (BETTERLITE, LITELLM):
        # ast-grep-ignore: no-string-mocking
        monkeypatch.setattr(module, "enable_anthropic_prompt_caching", enabled)
        # ast-grep-ignore: no-string-mocking
        monkeypatch.setattr(module, "anthropic_prompt_caching_ttl", ttl)


async def matched_body(
    server: MessagesServer, answer: OwnAnswer, **options: JsonValue
) -> dict[str, JsonValue]:
    call = reference_call(server.url)
    call["system"] = SYSTEM_BLOCKS
    call.update(options)
    reference = reference_dict(await LITELLM_ASYNC.acreate(**call))
    ours, theirs = server.calls
    assert own_dict(answer) == reference == RESPONSE
    assert ours["body"] == theirs["body"]
    return ours["body"]


def cache_body(
    model: str = MODEL, *, entry: CacheEntry = "create", **options: Unpack[CacheOptions]
) -> dict[str, JsonValue]:
    with MessagesServer() as server:
        call = common_call(server.url)
        call["model"] = model
        if entry == "create":
            ours = create(**call, system=SYSTEM_BLOCKS, **options)
        else:
            ours = asyncio.run(acreate(**call, system=SYSTEM_BLOCKS, **options))
        reference = FORWARDED.validate_python(options)
        return asyncio.run(matched_body(server, ours, model=model, **reference))


def assert_cached_turn(body: dict[str, JsonValue], control: dict[str, JsonValue]) -> None:
    block: dict[str, JsonValue] = {"type": "text", "text": "Hi", "cache_control": control}
    assert body["messages"] == [{"role": "user", "content": [block]}]
    assert "cache_control_injection_points" not in body
    assert "enable_prompt_caching" not in body


def assert_default_marks(body: dict[str, JsonValue], control: dict[str, JsonValue]) -> None:
    assert_cached_turn(body, control)
    assert body["system"] == [{"type": "text", "text": "be brief", "cache_control": control}]


def test_cache_configured(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=False)
    body = cache_body(cache_control_injection_points=USER_POINTS)
    assert_cached_turn(body, {"type": "ephemeral"})
    assert body["system"] == SYSTEM_BLOCKS


@pytest.mark.parametrize("entry", ["create", "acreate"])
def test_cache_typed_points(monkeypatch: pytest.MonkeyPatch, entry: CacheEntry) -> None:
    cache_globals(monkeypatch, enabled=False)
    points: list[CacheControlInjectionPoint] = [{
        "location": "message",
        "role": "user",
        "index": None,
        "control": {"type": "ephemeral", "ttl": "1h"},
    }]
    body = cache_body(entry=entry, cache_control_injection_points=points)
    assert_cached_turn(body, {"type": "ephemeral", "ttl": "1h"})
    assert body["system"] == SYSTEM_BLOCKS


def test_cache_inline_points(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=False)
    with MessagesServer() as server:
        call = common_call(server.url)
        # Both literals need their type context from the public function signature.
        sync = create(
            **call,
            system=SYSTEM_BLOCKS,
            cache_control_injection_points=[{
                "location": "message", "role": "user", "index": None,
                "control": {"type": "ephemeral", "ttl": "1h"},
            }],
        )
        pending = acreate(
            **call,
            system=SYSTEM_BLOCKS,
            cache_control_injection_points=[{
                "location": "message", "role": "user", "index": None,
                "control": {"type": "ephemeral", "ttl": "1h"},
            }],
        )
        assert own_dict(sync) == own_dict(asyncio.run(pending)) == RESPONSE
        first, second = server.calls
    assert first["body"] == second["body"]
    assert_cached_turn(first["body"], {"type": "ephemeral", "ttl": "1h"})
    assert first["body"]["system"] == SYSTEM_BLOCKS


def test_cache_global(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=True)
    body = cache_body()
    assert_default_marks(body, {"type": "ephemeral"})


def test_cache_unmapped_claude(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=True)
    model = "claude-sonnet-4-7"
    body = cache_body(model)
    assert body["model"] == model
    assert_default_marks(body, {"type": "ephemeral"})


@pytest.mark.parametrize("ttl", ["1h", "5m"])
def test_cache_ttl(monkeypatch: pytest.MonkeyPatch, ttl: str) -> None:
    cache_globals(monkeypatch, enabled=True, ttl=ttl)
    body = cache_body()
    assert_default_marks(body, {"type": "ephemeral", "ttl": ttl})


def test_cache_request_flag(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=False)
    body = cache_body(enable_prompt_caching=True)
    assert_default_marks(body, {"type": "ephemeral"})


def test_cache_acreate_flag(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=False)
    body = cache_body(entry="acreate", enable_prompt_caching=True)
    assert_default_marks(body, {"type": "ephemeral"})


async def async_user_point(server: MessagesServer) -> dict[str, JsonValue]:
    ours = await anthropic_messages(
        **common_call(server.url),
        system=SYSTEM_BLOCKS,
        cache_control_injection_points=USER_POINTS,
    )
    return await matched_body(server, ours, cache_control_injection_points=USER_POINTS)


def test_cache_async_entry(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=False)
    with MessagesServer() as server:
        body = asyncio.run(async_user_point(server))
    assert_cached_turn(body, {"type": "ephemeral"})
    assert body["system"] == SYSTEM_BLOCKS


def test_cache_acreate_points(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=False)
    body = cache_body(
        entry="acreate", cache_control_injection_points=USER_POINTS, enable_prompt_caching=True
    )
    assert_cached_turn(body, {"type": "ephemeral"})
    assert body["system"] == SYSTEM_BLOCKS


def test_cache_async_ttl(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=True, ttl="1h")
    body = cache_body(entry="acreate")
    assert_default_marks(body, {"type": "ephemeral", "ttl": "1h"})


def test_cache_off(monkeypatch: pytest.MonkeyPatch) -> None:
    cache_globals(monkeypatch, enabled=False)
    monkeypatch.setenv("LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING", "true")
    body = cache_body()
    assert body["messages"] == MESSAGES
    assert body["system"] == SYSTEM_BLOCKS
    assert "cache_control" not in body


def test_flag_returns_coroutine() -> None:
    with MessagesServer() as server:
        ours = own_dict(flagged_answer(server.url))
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
    payload = error_payload(failure.__cause__)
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


def test_internal_flags_dropped() -> None:
    values = payload_values(
        {"max_tokens": MAX_TOKENS, "messages": MESSAGES, "model": MODEL, "stream": False},
        {
            "_litellm_messages_presanitized": True,
            "is_async": False,
            "litellm_logging_obj": None,
            "timeout": TIMEOUT_SECONDS,
        },
    )
    forwarded = FORWARDED.validate_python(values["forwarded"])
    assert "_litellm_messages_presanitized" not in forwarded
    assert "is_async" not in forwarded
    assert "litellm_logging_obj" not in forwarded
    assert forwarded["timeout"] == TIMEOUT_SECONDS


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


def test_optional_provider_headers() -> None:
    entry: dict[str, JsonValue] = {
        "custom_llm_provider": PROVIDER,
        "extra_headers": {PROVIDER_HEADER: PROVIDER_HANDLE},
    }
    entries: list[JsonValue] = [entry]
    caller: dict[str, JsonValue] = {PROVIDER_HEADER: CALLER_HANDLE}
    with MessagesServer() as server:
        single = own_dict(create(**common_call(server.url), provider_specific_header=entry))
        single_reference = reference_dict(asyncio.run(awaited_provider_header(server.url, entry)))
        listed = own_dict(create(**common_call(server.url), provider_specific_header=entries))
        listed_reference = reference_dict(
            asyncio.run(awaited_provider_header(server.url, entries))
        )
        repeated = own_dict(
            create(
                **common_call(server.url),
                extra_headers=caller,
                provider_specific_header=entry,
            )
        )
        repeated_reference = reference_dict(
            asyncio.run(awaited_provider_header(server.url, entry, caller))
        )
        pairs = [header_pair(server, index) for index in (FIRST, THIRD, FIFTH)]
        bodies = [call["body"] for call in server.calls]
    assert single == single_reference == listed == listed_reference == RESPONSE
    assert repeated == repeated_reference == RESPONSE
    assert pairs == [(PROVIDER_HANDLE, PROVIDER_HANDLE)] * 3
    assert bodies[FIRST] == bodies[SECOND]
    assert bodies[THIRD] == bodies[FOURTH]
    assert bodies[FIFTH] == bodies[SIXTH]


def test_optional_auto_summary(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(REASONING_AUTO_SUMMARY, "true")
    with MessagesServer() as server:
        ours = own_dict(create(**common_call(server.url), thinking=THINKING))
        reference = reference_dict(asyncio.run(awaited_thinking(server.url)))
        bodies = [call["body"] for call in server.calls]
    assert ours == reference == RESPONSE
    assert bodies[FIRST] == bodies[SECOND]
    assert bodies[FIRST]["thinking"] == {**THINKING, "display": "summarized"}


def test_error_timeout_ends_call() -> None:
    with MessagesServer() as server:
        server.answer_delay = LATE_SECONDS
        with pytest.raises(Timeout) as from_timeout:
            create(**common_call(server.url), timeout=SHORT_TIMEOUT_TEXT)
        with pytest.raises(Timeout) as from_request_timeout:
            create(**common_call(server.url), request_timeout=SHORT_TIMEOUT_SECONDS)
        with pytest.raises(Timeout) as from_stream_timeout:
            create(**common_call(server.url), stream=True, stream_timeout=SHORT_TIMEOUT_TEXT)
        paths = [call["path"] for call in server.calls]
    assert paths == [MESSAGES_PATH, MESSAGES_PATH, MESSAGES_PATH]
    for caught in (from_timeout, from_request_timeout, from_stream_timeout):
        assert type(caught.value).__name__ == "Timeout"
        assert caught.value.status_code == STATUS_TIMEOUT
