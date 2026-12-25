import asyncio
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from types import TracebackType
from typing import ClassVar, Self, TypedDict

import pytest
from completion_server import GOOD_KEY, GOOD_MODEL
from messages_server import MessagesServer
from messages_server import GOOD_KEY as MESSAGES_KEY
from messages_server import MODEL as MESSAGES_MODEL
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


class ChatBody(TypedDict, total=False):
    model: str
    messages: list[dict[str, JsonValue]]
    stream: bool


class Message(TypedDict):
    role: str
    content: str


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
        messages = body.get("messages", [])
        if any(message.get("content") == "fail" for message in messages):
            self._error()
            return
        if body.get("stream") is True:
            self._stream()
            return
        self._reply(self._payload(messages))

    def _payload(self, messages: list[dict[str, JsonValue]]) -> dict[str, JsonValue]:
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


def content_of(messages: list[dict[str, JsonValue]]) -> str:
    for message in reversed(messages):
        content = message.get("content")
        if isinstance(content, str):
            return content
    return CONTENT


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


def completion_request(
    *, stream: bool = False, model: str = "gpt-group", content: str = "hi"
) -> str:
    request: dict[str, JsonValue] = {
        "model": model,
        "messages": [{"role": "user", "content": content}],
    }
    if stream:
        request["stream"] = True
    return json.dumps(request)


def messages_request(*, stream: bool = False) -> str:
    request: dict[str, JsonValue] = {
        "model": "claude-group",
        "messages": [{"role": "user", "content": "Hi"}],
        "max_tokens": 32,
    }
    if stream:
        request["stream"] = True
    return json.dumps(request)


def chat_text(answer: str | _native.NativeRouterChatStream) -> str:
    if isinstance(answer, str):
        return answer
    raise AssertionError("the call answered with a stream")


def chat_stream(answer: str | _native.NativeRouterChatStream) -> _native.NativeRouterChatStream:
    if isinstance(answer, _native.NativeRouterChatStream):
        return answer
    raise AssertionError("the call answered without a stream")


def messages_text(answer: str | _native.NativeRouterMessagesStream | bytes) -> str:
    if isinstance(answer, str):
        return answer
    raise AssertionError("the messages call did not answer with JSON text")


def messages_stream(
    answer: str | _native.NativeRouterMessagesStream | bytes,
) -> _native.NativeRouterMessagesStream:
    if isinstance(answer, _native.NativeRouterMessagesStream):
        return answer
    raise AssertionError("the messages call answered without a stream")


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


def hidden_of(answer: dict[str, JsonValue]) -> dict[str, JsonValue]:
    return ANSWER.validate_python(answer["_hidden_params"])


def error_payload(raised: pytest.ExceptionInfo[_native.NativeError]) -> ErrorPayload:
    return ERROR.validate_json(str(raised.value))


def test_settings_unknown_key_raises_a_value_error() -> None:
    with pytest.raises(_native.NativeError) as raised:
        _native.NativeRouter('{"custom_routing_strategy": 1}')
    payload = error_payload(raised)
    assert payload["type"] == "ValueError"
    assert "custom_routing_strategy" in payload["message"]


def test_settings_malformed_text_raises_a_native_error() -> None:
    with pytest.raises(_native.NativeError) as raised:
        _native.NativeRouter('{"model_list": [')
    assert error_payload(raised)["type"] == "ValueError"


def test_blocking_completion_frees_the_gil(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer(delay=SLOW) as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        progress = Progress()
        worker = threading.Thread(target=progress.run_until_stopped, daemon=True)
        worker.start()
        try:
            text = chat_text(router.completion(completion_request()))
        finally:
            progress.stopped.set()
            worker.join()
        url = chat.url
    answer = ANSWER.validate_json(text)
    assert answer_content(answer) == "hi"
    hidden = hidden_of(answer)
    assert hidden["api_base"] == url
    assert isinstance(hidden["model_id"], str)
    assert progress.count > COUNTER_FLOOR


def test_priority_request_runs_through_router_scheduler(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        request: dict[str, JsonValue] = {
            "model": "gpt-group",
            "messages": [{"role": "user", "content": "queued"}],
            "priority": 0,
        }
        answer = chat_text(asyncio.run(router.acompletion(json.dumps(request))))
    assert answer_content(ANSWER.validate_json(answer)) == "queued"


async def both_calls(router: _native.NativeRouter) -> tuple[str, str]:
    chat = asyncio.ensure_future(router.acompletion(completion_request()))
    messages = asyncio.ensure_future(router.anthropic_messages(messages_request()))
    first = chat_text(await chat)
    second = messages_text(await messages)
    return first, second


def test_async_calls_run_acompletion_and_anthropic_messages(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer(delay=SLOW) as chat, MessagesServer() as messages:
        messages.answer_delay = SLOW
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        started = time.monotonic()
        first, second = asyncio.run(both_calls(router))
        elapsed = time.monotonic() - started
    assert answer_content(ANSWER.validate_json(first)) == "hi"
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
    answer = await router.acompletion(completion_request(stream=True))
    stream = chat_stream(answer)
    chunks = await drain_chat(stream)
    hidden = ANSWER.validate_json(stream.hidden_params())
    await stream.aclose()
    await stream.aclose()
    assert await stream.anext_chunk() is None
    return chunks, hidden


def test_stream_gives_chunks_hidden_params_and_one_close(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        chunks, hidden = asyncio.run(chat_stream_session(router))
        url = chat.url
    assert contents_of(chunks) == list(STREAM_PARTS)
    assert hidden["api_base"] == url
    assert isinstance(hidden["model_id"], str)


def test_blocking_stream_gives_chunks_and_ends(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        stream = chat_stream(router.completion(completion_request(stream=True)))
        chunks: list[str] = []
        while (chunk := stream.next_chunk()) is not None:
            chunks.append(chunk)
        stream.close()
        stream.close()
        assert stream.next_chunk() is None
    assert contents_of(chunks) == list(STREAM_PARTS)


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
    answer = await router.anthropic_messages(messages_request(stream=True))
    stream = messages_stream(answer)
    body = await drain_messages(stream)
    hidden = ANSWER.validate_json(stream.hidden_params())
    model = stream.model()
    assert stream.fallback_headers_adopted() is False
    assert stream.has_buffered_provider_output() is False
    await stream.aclose()
    await stream.aclose()
    assert await stream.anext_chunk() is None
    return body, hidden, model


def test_messages_stream_gives_chunks_hidden_params_and_one_close(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        body, hidden, model = asyncio.run(messages_stream_session(router))
        url = messages.url
    assert b"message_stop" in body
    assert model == f"anthropic/{MESSAGES_MODEL}"
    assert hidden["api_base"] == url


def test_batch_returns_answers_in_order_and_errors_as_items(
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
        items = BATCH.validate_json(
            asyncio.run(router.batch_one_model_multiple_requests(json.dumps(request)))
        )
    assert answer_content(items[0]) == "one"
    assert items[1]["error"] is True
    assert items[1]["type"] == "BadRequestError"
    assert items[1]["status_code"] == BAD_REQUEST
    assert answer_content(items[2]) == "three"


def test_batch_fastest_returns_one_answer(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
        text = chat_text(
            asyncio.run(
                router.batch_fastest_response(
                    completion_request(model="gpt-group,backup-group")
                )
            )
        )
    assert answer_content(ANSWER.validate_json(text)) == "hi"


def test_request_malformed_text_raises_a_native_error(monkeypatch: pytest.MonkeyPatch) -> None:
    with RouterServer() as chat, MessagesServer() as messages:
        prepare_env(monkeypatch, chat, messages)
        router = router_for(chat, messages)
    with pytest.raises(_native.NativeError) as raised:
        router.completion("{")
    assert error_payload(raised)["type"] == "ValueError"


def test_generic_call_unknown_type_raises_a_native_error() -> None:
    with pytest.raises(_native.NativeError) as raised:
        asyncio.run(
            _native.NativeRouter("{}").generic_call(
                json.dumps({"call_type": "unregistered", "args": {}})
            )
        )
    payload = error_payload(raised)
    assert payload["type"] == "ValueError"
    assert "unregistered" in payload["message"]
