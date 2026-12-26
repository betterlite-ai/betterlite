import asyncio
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, Required, Self, TypedDict

import pytest
from completion_server import GOOD_KEY, GOOD_MODEL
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
SERIAL_LIMIT = SLOW * 2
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

    def __init__(self, *, delay: float = 0.0) -> None:
        super().__init__((HOST, 0), _Handler)
        self.delay = delay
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
        time.sleep(self.owner.delay)
        messages = body["messages"]
        if any(message.get("content") == "fail" for message in messages):
            self._error()
            return
        if body.get("stream") is True:
            self._stream()
            return
        self._reply(self._payload(messages))

    def _payload(self, messages: list[Message]) -> dict[str, JsonValue]:
        message: dict[str, JsonValue] = {"role": "assistant", "content": content_of(messages)}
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


def content_of(messages: list[Message]) -> str:
    return messages[-1]["content"] if messages else CONTENT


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


def request_text(
    model: str,
    content: str,
    *,
    stream: bool = False,
    max_tokens: int | None = None,
) -> str:
    request: dict[str, JsonValue] = {
        "model": model,
        "messages": [{"role": "user", "content": content}],
    }
    if stream:
        request["stream"] = True
    if max_tokens is not None:
        request["max_tokens"] = max_tokens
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


def test_blocking_declared_deployment_id(monkeypatch: pytest.MonkeyPatch) -> None:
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


async def both_calls(router: _native.NativeRouter) -> tuple[str, str]:
    request: dict[str, JsonValue] = {
        "model": "gpt-group",
        "messages": [{"role": "user", "content": "queued"}],
        "priority": 0,
    }
    first, second = await asyncio.gather(
        router.acompletion(json.dumps(request)),
        router.anthropic_messages(request_text("claude-group", "Hi", max_tokens=32)),
        return_exceptions=True,
    )
    if isinstance(first, BaseException):
        raise first
    if isinstance(second, BaseException):
        raise second
    return TEXT.validate_python(first), TEXT.validate_python(second)


def test_async_calls_priority(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer(delay=SLOW) as chat, MessagesServer() as messages:
        messages.answer_delay = SLOW
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        started = time.monotonic()
        first, second = asyncio.run(both_calls(router))
        elapsed = time.monotonic() - started
    assert answer_content(ANSWER.validate_json(first)) == "queued"
    assert ANSWER.validate_json(second)["id"] == "msg_test"
    assert elapsed < SERIAL_LIMIT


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


def test_async_chat_stream(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        chunks, hidden = asyncio.run(chat_stream_session(router))
        url = chat.url
    assert contents_of(chunks) == list(STREAM_PARTS)
    assert hidden["api_base"] == url
    assert TEXT.validate_python(hidden["model_id"])


def test_messages_stream(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        body, messages_hidden, model = asyncio.run(messages_stream_session(router))
        messages_url = messages.url
    assert b"message_stop" in body
    assert model == f"anthropic/{MESSAGES_MODEL}"
    assert messages_hidden["api_base"] == messages_url


def test_blocking_stream(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        stream = expect_chat_stream(
            router.completion(request_text("gpt-group", "hi", stream=True))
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


def test_batch_order_errors(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        request: dict[str, JsonValue] = {
            "model": "gpt-group",
            "messages": [
                [{"role": "user", "content": "one"}],
                [{"role": "user", "content": "fail"}],
                [{"role": "user", "content": "three"}],
            ],
        }
        items = asyncio.run(batch_items(router, json.dumps(request)))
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


def test_batch_fastest(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        text = asyncio.run(fastest_answer(router))
    assert answer_content(ANSWER.validate_json(text)) == "hi"


def test_bad_request_json(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
    with pytest.raises(_native.NativeError) as raised:
        router.completion("{")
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
