import asyncio
import json
import threading
import time
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, NamedTuple, Required, Self, TypedDict

import pytest
from completion_server import (
    BAD_KEY,
    GOOD_KEY,
    GOOD_MODEL,
    UNKNOWN_MODEL,
    CompletionServer,
    header_of,
)
from messages_server import GOOD_KEY as MESSAGES_KEY
from messages_server import MODEL as MESSAGES_MODEL
from messages_server import MessagesServer
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from betterlite import _native

HOST = "127.0.0.1"
OK = 200
BAD_REQUEST = 400
SLOW = 0.4
TICK = 0.01
COUNTER_FLOOR = 5
OVERLAP_TIMEOUT = 10.0
STREAM_PARTS = ("a", "b", "c")
CONTENT = "hello"
CREATED = 1700000000
COMPLETION_ID = "chatcmpl-1"
INVALID_SETTINGS = [
    ('{"custom_routing_strategy": 1}', "custom_routing_strategy"),
    ('{"retry_policy": {"RateLimitErrorRetry": 2}}', "retry_policy.RateLimitErrorRetry"),
    ('{"retry_policy": {"DefaultRetries": false}}', "retry_policy.DefaultRetries"),
]


class Message(TypedDict):
    role: str
    content: str


class ChatBody(TypedDict, total=False):
    model: str
    messages: Required[list[Message]]
    stream: bool


class Choice(TypedDict):
    message: Message


class Delta(TypedDict, total=False):
    content: str


class StreamChoice(TypedDict, total=False):
    delta: Delta


class ErrorPayload(TypedDict):
    type: str
    message: str


REQUEST: TypeAdapter[ChatBody] = TypeAdapter(ChatBody)
ANSWER: TypeAdapter[dict[str, JsonValue]] = TypeAdapter(dict[str, JsonValue])
BATCH: TypeAdapter[list[dict[str, JsonValue]]] = TypeAdapter(list[dict[str, JsonValue]])
CHOICES: TypeAdapter[list[Choice]] = TypeAdapter(list[Choice])
STREAM_CHOICES: TypeAdapter[list[StreamChoice]] = TypeAdapter(list[StreamChoice])
ERROR: TypeAdapter[ErrorPayload] = TypeAdapter(ErrorPayload)
TEXT: TypeAdapter[str] = TypeAdapter(str)


class RouterServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(
        self, *, delay: float = 0.0, overlap: threading.Barrier | None = None
    ) -> None:
        super().__init__((HOST, 0), _Handler)
        self.delay = delay
        self.overlap = overlap
        _Handler.owner = self
        self.thread = threading.Thread(target=self.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.server_port}/v1"

    @override
    def __enter__(self) -> Self:
        return self

    @override
    def __exit__(
        self,
        _exc_type: type[BaseException] | None,
        _exc_value: BaseException | None,
        _traceback: TracebackType | None,
    ) -> None:
        self.shutdown()
        self.server_close()
        self.thread.join()


class _Handler(BaseHTTPRequestHandler):
    owner: ClassVar[RouterServer]

    def do_POST(self) -> None:
        declared = self.headers.get("Content-Length")
        raw = b"{}" if declared is None else self.rfile.read(int(declared))
        body = REQUEST.validate_json(raw)
        if self.owner.overlap is not None:
            self.owner.overlap.wait()
        time.sleep(self.owner.delay)
        messages = body["messages"]
        if any(message["content"] == "fail" for message in messages):
            self._error()
            return
        if body.get("stream") is True:
            self._stream()
            return
        self._reply(self._payload(messages))

    def _payload(self, messages: list[Message]) -> dict[str, JsonValue]:
        content = messages[-1]["content"] if messages else CONTENT
        message: dict[str, JsonValue] = {"role": "assistant", "content": content}
        choice: dict[str, JsonValue] = {
            "index": 0,
            "message": message,
            "finish_reason": "stop",
        }
        return {
            "id": COMPLETION_ID,
            "object": "chat.completion",
            "created": CREATED,
            "model": GOOD_MODEL,
            "choices": [choice],
        }

    def _stream(self) -> None:
        self.send_response(OK)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for part in STREAM_PARTS:
            choice: dict[str, JsonValue] = {
                "index": 0,
                "delta": {"content": part},
                "finish_reason": None,
            }
            frame: dict[str, JsonValue] = {
                "id": COMPLETION_ID,
                "object": "chat.completion.chunk",
                "created": CREATED,
                "model": GOOD_MODEL,
                "choices": [choice],
            }
            self.wfile.write(f"data: {json.dumps(frame)}\n\n".encode())
            self.wfile.flush()
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def _error(self) -> None:
        payload: dict[str, JsonValue] = {
            "error": {"message": "the request failed", "type": "invalid_request_error"},
        }
        self._reply(payload, status=BAD_REQUEST)

    def _reply(self, payload: dict[str, JsonValue], *, status: int = OK) -> None:
        encoded = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        self.end_headers()
        self.wfile.write(encoded)


class Progress:
    def __init__(self) -> None:
        self.count = 0
        self.stopped = threading.Event()

    def run_until_stopped(self) -> None:
        while not self.stopped.is_set():
            self.count += 1
            time.sleep(TICK)


def prepare_env(
    monkeypatch: pytest.MonkeyPatch, chat: RouterServer, messages: MessagesServer
) -> None:
    monkeypatch.setenv("OPENAI_API_BASE", chat.url)
    monkeypatch.setenv("OPENAI_API_KEY", GOOD_KEY)
    monkeypatch.setenv("ANTHROPIC_API_BASE", messages.url)
    monkeypatch.setenv("ANTHROPIC_API_KEY", MESSAGES_KEY)


def deployment(model_name: str, model: str, base: str, key: str) -> dict[str, JsonValue]:
    params: dict[str, JsonValue] = {"model": model, "api_base": base, "api_key": key}
    return {"model_name": model_name, "litellm_params": params}


def router_for(chat: RouterServer, messages: MessagesServer) -> _native.NativeRouter:
    deployments: list[JsonValue] = [
        deployment("gpt-group", "openai/gpt-4o", chat.url, GOOD_KEY),
        deployment("backup-group", "openai/gpt-4o", chat.url, GOOD_KEY),
        deployment(
            "claude-group", f"anthropic/{MESSAGES_MODEL}", messages.url, MESSAGES_KEY
        ),
    ]
    settings: dict[str, JsonValue] = {"model_list": deployments, "num_retries": 0}
    return _native.NativeRouter(json.dumps(settings))


class LiveRouter(NamedTuple):
    router: _native.NativeRouter
    chat_url: str
    messages_url: str


@pytest.fixture(autouse=False)
def live_router(monkeypatch: pytest.MonkeyPatch) -> Iterator[LiveRouter]:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        yield LiveRouter(router_for(chat, messages), chat.url, messages.url)


def request_text(
    model: str,
    content: str,
    *,
    stream: bool = False,
    max_tokens: int | None = None,
    priority: int | None = None,
) -> str:
    request: dict[str, JsonValue] = {
        "model": model,
        "messages": [{"role": "user", "content": content}],
    }
    if stream:
        request["stream"] = True
    if max_tokens is not None:
        request["max_tokens"] = max_tokens
    if priority is not None:
        request["priority"] = priority
    return json.dumps(request)


def contents_of(chunks: list[str]) -> list[str]:
    contents: list[str] = []
    for text in chunks:
        chunk = ANSWER.validate_json(text)
        for choice in STREAM_CHOICES.validate_python(chunk["choices"]):
            delta = choice.get("delta")
            if delta is None:
                continue
            content = delta.get("content")
            if content is not None:
                contents.append(content)
    return contents


def answer_content(answer: dict[str, JsonValue]) -> str:
    choices = CHOICES.validate_python(answer["choices"])
    return choices[0]["message"]["content"]


def expect_chat_text(answer: str | _native.NativeRouterChatStream) -> str:
    match answer:
        case str() as text:
            return text
        case _native.NativeRouterChatStream():
            raise AssertionError("completion did not return response text")


def expect_chat_stream(
    answer: str | _native.NativeRouterChatStream,
) -> _native.NativeRouterChatStream:
    match answer:
        case _native.NativeRouterChatStream() as stream:
            return stream
        case str():
            raise AssertionError("completion did not return a chat stream")


def expect_messages_stream(
    answer: str | _native.NativeRouterMessagesStream | bytes,
) -> _native.NativeRouterMessagesStream:
    match answer:
        case _native.NativeRouterMessagesStream() as stream:
            return stream
        case str():
            raise AssertionError("messages call did not return a messages stream")
        case bytes():
            raise AssertionError("messages call did not return a messages stream")


@pytest.mark.parametrize(("settings", "field"), INVALID_SETTINGS)
def test_blocking_invalid_settings(settings: str, field: str) -> None:
    with pytest.raises(_native.NativeError) as raised:
        _native.NativeRouter(settings)
    payload = ERROR.validate_json(str(raised.value))
    assert payload["type"] == "ValueError"
    assert field in payload["message"]


def test_bad_settings_json() -> None:
    with pytest.raises(_native.NativeError) as raised:
        _native.NativeRouter('{"model_list": [')
    assert ERROR.validate_json(str(raised.value))["type"] == "ValueError"


def test_blocking_deployment_id(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        entry = deployment("group", "openai/gpt-4o", chat.url, GOOD_KEY)
        entry["model_info"] = {"id": "east"}
        settings: dict[str, JsonValue] = {"model_list": [entry], "num_retries": 0}
        router = _native.NativeRouter(json.dumps(settings))
        text = expect_chat_text(router.completion(request_text("group", "routed")))
    answer = ANSWER.validate_json(text)
    assert answer_content(answer) == "routed"
    assert ANSWER.validate_python(answer["_hidden_params"])["model_id"] == "east"


def primary_args(model: str, base: str, key: str) -> dict[str, JsonValue]:
    messages: list[JsonValue] = [{"role": "user", "content": "fail"}]
    return {
        "model": f"openai/{model}",
        "model_info": {"id": "east"},
        "api_base": base,
        "api_key": key,
        "messages": messages,
    }


def fallback_answer(model: str, base: str, key: str, fallback: JsonValue) -> dict[str, JsonValue]:
    arguments = primary_args(model, base, key)
    arguments["fallbacks"] = [fallback]
    session = _native.NativeSession('{"environment": {}}')
    wire: dict[str, JsonValue] = {"arguments": arguments}
    result = session.completion(json.dumps(wire))
    return ANSWER.validate_json(TEXT.validate_python(result))


def test_blocking_string_fallback() -> None:
    with CompletionServer() as server:
        answer = fallback_answer(UNKNOWN_MODEL, server.url, GOOD_KEY, f"openai/{GOOD_MODEL}")
    assert [call["body"].get("model") for call in server.calls] == [UNKNOWN_MODEL, GOOD_MODEL]
    assert answer["model"] == GOOD_MODEL


def test_blocking_dict_fallback() -> None:
    with RouterServer() as primary, CompletionServer() as backup:
        fallback: dict[str, JsonValue] = {
            "model": f"openai/{GOOD_MODEL}",
            "api_base": backup.url,
            "api_key": GOOD_KEY,
        }
        answer = fallback_answer("gpt-4o-mini", primary.url, BAD_KEY, fallback)
    (call,) = backup.calls
    assert header_of(call, "Authorization") == f"Bearer {GOOD_KEY}"
    assert call["body"].get("model") == GOOD_MODEL
    assert answer["model"] == GOOD_MODEL


async def retry_with_defaults(primary: str, backup: str) -> dict[str, JsonValue]:
    arguments = primary_args(GOOD_MODEL, primary, BAD_KEY)
    settings: dict[str, JsonValue] = {
        "model_fallbacks": [{"api_base": backup, "api_key": GOOD_KEY}],
    }
    session = _native.NativeSession('{"environment": {}}')
    wire: dict[str, JsonValue] = {"arguments": arguments, "settings": settings}
    result = await session.acompletion(json.dumps(wire))
    return ANSWER.validate_json(TEXT.validate_python(result))


def test_async_calls_fallback() -> None:
    with RouterServer() as primary, CompletionServer() as backup:
        answer = asyncio.run(retry_with_defaults(primary.url, backup.url))
    hidden = ANSWER.validate_python(answer["_hidden_params"])
    headers = ANSWER.validate_python(hidden["additional_headers"])
    assert headers["x-litellm-attempted-fallbacks"] == 1
    assert [call["body"].get("model") for call in backup.calls] == [GOOD_MODEL]


def test_blocking_completion_gil(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer(delay=SLOW) as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        progress = Progress()
        worker = threading.Thread(target=progress.run_until_stopped, daemon=True)
        worker.start()
        try:
            text = expect_chat_text(router.completion(request_text("gpt-group", "hi")))
        finally:
            progress.stopped.set()
            worker.join()
        url = chat.url
    answer = ANSWER.validate_json(text)
    assert answer_content(answer) == "hi"
    hidden = ANSWER.validate_python(answer["_hidden_params"])
    assert hidden["api_base"] == url
    assert TEXT.validate_python(hidden["model_id"])
    assert progress.count > COUNTER_FLOOR


class PairedMessages(MessagesServer):
    def __init__(self, overlap: threading.Barrier) -> None:
        self.overlap = overlap
        super().__init__()

    @override
    def record(self, path: str, headers: dict[str, str], body: dict[str, JsonValue]) -> None:
        super().record(path, headers, body)
        self.overlap.wait()


async def both_calls(router: _native.NativeRouter, overlap: threading.Barrier) -> tuple[str, str]:
    queued = request_text("gpt-group", "queued", priority=0)
    prompt = request_text("claude-group", "Hi", max_tokens=32)
    chat = asyncio.ensure_future(router.acompletion(queued))
    messages = asyncio.ensure_future(router.anthropic_messages(prompt))
    # Neither provider can answer until both requests arrive and the loop schedules this wait.
    await asyncio.gather(chat, messages, asyncio.to_thread(overlap.wait), return_exceptions=True)
    assert not overlap.broken, "the native calls and event loop did not overlap"
    return TEXT.validate_python(chat.result()), TEXT.validate_python(messages.result())


def test_async_calls_priority(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    overlap = threading.Barrier(3, timeout=OVERLAP_TIMEOUT)
    with RouterServer(overlap=overlap) as chat, PairedMessages(overlap) as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        first, second = asyncio.run(both_calls(router, overlap))
    assert answer_content(ANSWER.validate_json(first)) == "queued"
    assert ANSWER.validate_json(second)["id"] == "msg_test"


async def drain_chat(stream: _native.NativeRouterChatStream) -> list[str]:
    chunks: list[str] = []
    while True:
        chunk = await stream.anext_chunk()
        if chunk is None:
            break
        chunks.append(chunk)
    return chunks


async def chat_stream_session(
    router: _native.NativeRouter,
) -> tuple[list[str], dict[str, JsonValue]]:
    stream = expect_chat_stream(
        await router.acompletion(request_text("gpt-group", "hi", stream=True))
    )
    chunks = await drain_chat(stream)
    hidden = ANSWER.validate_json(stream.hidden_params())
    await stream.aclose()
    await stream.aclose()
    assert await stream.anext_chunk() is None
    return chunks, hidden


def test_async_chat_stream(live_router: LiveRouter) -> None:
    chunks, hidden = asyncio.run(chat_stream_session(live_router.router))
    assert contents_of(chunks) == list(STREAM_PARTS)
    assert hidden["api_base"] == live_router.chat_url
    assert TEXT.validate_python(hidden["model_id"])


def test_messages_stream(live_router: LiveRouter) -> None:
    body, hidden, model = asyncio.run(messages_stream_session(live_router.router))
    assert b"message_stop" in body
    assert model == f"anthropic/{MESSAGES_MODEL}"
    assert hidden["api_base"] == live_router.messages_url


def test_blocking_stream(live_router: LiveRouter) -> None:
    stream = expect_chat_stream(
        live_router.router.completion(request_text("gpt-group", "hi", stream=True))
    )
    chunks = drain_blocking_chat(stream)
    stream.close()
    stream.close()
    assert stream.next_chunk() is None
    assert contents_of(chunks) == list(STREAM_PARTS)


def drain_blocking_chat(stream: _native.NativeRouterChatStream) -> list[str]:
    chunks: list[str] = []
    while True:
        chunk = stream.next_chunk()
        if chunk is None:
            return chunks
        chunks.append(chunk)


async def drain_messages(stream: _native.NativeRouterMessagesStream) -> bytes:
    body = b""
    while True:
        chunk = await stream.anext_chunk()
        if chunk is None:
            return body
        body += chunk


async def messages_stream_session(
    router: _native.NativeRouter,
) -> tuple[bytes, dict[str, JsonValue], str | None]:
    stream = expect_messages_stream(
        await router.anthropic_messages(
            request_text("claude-group", "Hi", stream=True, max_tokens=32)
        )
    )
    body = await drain_messages(stream)
    hidden = ANSWER.validate_json(stream.hidden_params())
    model = stream.model()
    assert stream.fallback_headers_adopted() is False
    assert stream.has_buffered_provider_output() is False
    assert stream.chunks_json() is None
    assert stream.messages_json() is None
    await stream.aclose()
    await stream.aclose()
    assert await stream.anext_chunk() is None
    return body, hidden, model


async def batch_items(
    router: _native.NativeRouter, request: str
) -> list[dict[str, JsonValue]]:
    answer = await router.batch_one_model_multiple_requests(request)
    return BATCH.validate_json(answer)


def test_batch_order_errors(live_router: LiveRouter) -> None:
    request: dict[str, JsonValue] = {
        "model": "gpt-group",
        "messages": [
            [{"role": "user", "content": "one"}],
            [{"role": "user", "content": "fail"}],
            [{"role": "user", "content": "three"}],
        ],
    }
    items = asyncio.run(batch_items(live_router.router, json.dumps(request)))
    assert answer_content(items[0]) == "one"
    assert items[1]["error"] is True
    assert items[1]["type"] == "BadRequestError"
    assert items[1]["status_code"] == BAD_REQUEST
    assert answer_content(items[2]) == "three"


async def fastest_answer(router: _native.NativeRouter) -> str:
    answer = await router.batch_fastest_response(
        request_text("gpt-group,backup-group", "hi")
    )
    return TEXT.validate_python(answer)


def test_batch_fastest(live_router: LiveRouter) -> None:
    text = asyncio.run(fastest_answer(live_router.router))
    assert answer_content(ANSWER.validate_json(text)) == "hi"


def test_bad_request_json(live_router: LiveRouter) -> None:
    with pytest.raises(_native.NativeError) as raised:
        live_router.router.completion("{")
    assert ERROR.validate_json(str(raised.value))["type"] == "ValueError"


async def generic_error_payload(router: _native.NativeRouter, request: str) -> ErrorPayload:
    try:
        await router.generic_call(request)
    except _native.NativeError as error:
        return ERROR.validate_json(str(error))
    raise AssertionError("the invalid generic call was accepted")


def test_async_calls_unknown_type() -> None:
    request: dict[str, JsonValue] = {"call_type": "video_generation", "args": {}}
    payload = asyncio.run(
        generic_error_payload(_native.NativeRouter("{}"), json.dumps(request))
    )
    assert payload["type"] == "ValueError"
    assert "video_generation" in payload["message"]


def test_async_calls_bad_model() -> None:
    request: dict[str, JsonValue] = {
        "call_type": "anthropic_messages",
        "args": {"model": False},
    }
    payload = asyncio.run(
        generic_error_payload(_native.NativeRouter("{}"), json.dumps(request))
    )
    assert payload["type"] == "Exception"
    assert payload["message"] == "the model argument is not a string"
