import asyncio
import json
from collections.abc import Mapping
from contextlib import closing
from http import HTTPStatus
from threading import Event
from typing import Final, Protocol, runtime_checkable

import pytest
import test_text_completion as text
from pydantic import JsonValue
from typing_extensions import override

from betterlite._native import NativeRouter, NativeRouterEndpoints
from betterlite._router.endpoint_table import Answer
from betterlite._router.endpoints import RouterEndpoints
from betterlite._text.stream import TextCompletionStreamWrapper
from betterlite._tool_calls import TOOL_CALLS
from betterlite.exceptions import (
    BadGatewayError,
    BadRequestError,
    InternalServerError,
    MidStreamFallbackError,
    RateLimitError,
    ServiceUnavailableError,
)
from betterlite.exceptions._openai_base import APIStatusError
from betterlite.router import Router
from betterlite.types.utils import ModelResponseStream, TextCompletionResponse, Usage

REASONING_TOKENS: Final = 4


@pytest.mark.parametrize("override", [True, False, None])
def test_deployment_stream_options(*, override: bool | None) -> None:
    with closing(text.TextServer()) as server:
        asyncio.run(check_stream_options(server, text.TEXT_MODEL, override=override))


class UsageHandler(text.TextHandler):
    def send_choices(self, delta: dict[str, JsonValue], finish: dict[str, JsonValue]) -> None:
        self.start_stream()
        self.frame(delta)
        self.frame(finish)

    def finish_with_usage(self, report: dict[str, JsonValue]) -> None:
        self.frame(report)
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


class ChatUsageHandler(UsageHandler):
    @override
    def chat_stream(self) -> None:
        delta = text.chat_frame("hi", None)
        delta["service_tier"] = "priority"
        self.send_choices(delta, text.chat_frame(None, text.FINISH_REASON))
        report = text.usage_frame()
        report.update(
            model=text.CHAT_MODEL, object="chat.completion.chunk", id=text.CHAT_ID,
            service_tier="default",
        )
        self.finish_with_usage(report)


class ChatFailureServer(text.TextServer):
    def __init__(self, frames: list[dict[str, JsonValue]]) -> None:
        self.frames = frames
        super().__init__()
        self.RequestHandlerClass = ChatFailureHandler


class ChatFailureHandler(text.TextHandler):
    @override
    def chat_stream(self) -> None:
        self.start_stream()
        match self.owner:
            case ChatFailureServer(frames=frames):
                for frame in frames:
                    self.frame(frame)
            case text.TextServer():
                raise AssertionError("expected chat error frames")


async def chat_failure_stream(server: ChatFailureServer) -> TextCompletionStreamWrapper:
    deployment: dict[str, JsonValue] = {
        "model_name": "public",
        "litellm_params": {
            "model": f"openai/{text.CHAT_MODEL}", "api_base": server.url, "api_key": text.GOOD_KEY,
        },
    }
    router = Router(model_list=[deployment], num_retries=0)
    answer = await router.atext_completion("public", "hello", stream=True, max_retries=0)
    return require_text_stream(answer)


@pytest.mark.parametrize(("frame", "parts"), [
    ({"error": {"message": "unavailable", "code": 503}}, []),
    ({"error": {"message": "provider failed", "code": 400}}, ["hi", " there"]),
    (text.chat_frame(None, "error"), ["hi"]),
])
def test_chat_stream_failure(frame: dict[str, JsonValue], parts: list[str]) -> None:
    frames = [text.chat_frame(part, None) for part in parts]
    with closing(ChatFailureServer([*frames, frame])) as server:
        error = asyncio.run(read_chat_failure(server, parts))
        assert len(server.calls) == 1
    assert error.status_code == HTTPStatus.INTERNAL_SERVER_ERROR
    assert error.response is not None
    assert error.response.status_code == error.status_code
    assert error.generated_content == "".join(parts)
    assert error.is_pre_first_chunk is (not parts)


async def read_chat_failure(server: ChatFailureServer, parts: list[str]) -> MidStreamFallbackError:
    stream = await chat_failure_stream(server)
    for part in parts:
        chunk = await anext(stream)
        assert chunk.choices[0].text == part
    with pytest.raises(MidStreamFallbackError) as raised:
        await anext(stream)
    return raised.value


def test_chat_rate_limit_cause() -> None:
    frame: dict[str, JsonValue] = {"error": {
        "message": "Rate limit reached", "param": "max_tokens", "code": "over_quota",
    }}
    with closing(ChatFailureServer([frame])) as server:
        error = asyncio.run(read_chat_failure(server, []))
    assert error.status_code == HTTPStatus.TOO_MANY_REQUESTS
    match error.original_exception:
        case RateLimitError() as cause:
            assert cause.type == "throttling_error"
            assert cause.param == "max_tokens"
            assert cause.code == "429"
        case Exception() | None:
            raise AssertionError(error.original_exception)


@pytest.mark.parametrize("code", ["invalid_value", 400, "400"])
def test_chat_bad_request_fields(code: str | int) -> None:
    frame: dict[str, JsonValue] = {"error": {
        "message": "invalid_request_error", "type": "invalid_request_error",
        "param": "max_tokens", "code": code,
    }}
    with closing(ChatFailureServer([frame])) as server:
        error = asyncio.run(read_bad_request(server))
    assert error.status_code == HTTPStatus.BAD_REQUEST
    assert error.type == "invalid_request_error"
    assert error.param == "max_tokens"
    assert error.code == code


async def read_bad_request(server: ChatFailureServer) -> BadRequestError:
    stream = await chat_failure_stream(server)
    with pytest.raises(BadRequestError) as raised:
        await anext(stream)
    return raised.value


@pytest.mark.parametrize("override", [None, False])
def test_chat_stream_options(*, override: bool | None) -> None:
    with closing(text.TextServer()) as server:
        server.RequestHandlerClass = ChatUsageHandler
        asyncio.run(check_stream_options(server, text.CHAT_MODEL, override=override))
        (sent,) = server.calls
        assert sent["path"] == text.CHAT_PATH
        assert sent["body"]["model"] == text.CHAT_MODEL
        assert sent["body"]["messages"] == [{"role": "user", "content": "hello"}]
        assert "prompt" not in sent["body"]


def test_chat_stream_extensions() -> None:
    with closing(text.TextServer()) as server:
        server.RequestHandlerClass = ChatUsageHandler
        router = text_router(server, {"model": f"openai/{text.CHAT_MODEL}"})
        asyncio.run(read_chat_extensions(router))
        (sent,) = server.calls
    assert sent["path"] == text.CHAT_PATH
    assert text.header_of(sent, "X-Test") == "works"
    assert sent["body"]["extension"] == "test"
    assert "extra_headers" not in sent["body"]
    assert "extra_body" not in sent["body"]


async def read_chat_extensions(router: RouterEndpoints) -> None:
    answer = await router.atext_completion(
        "public", "hi", stream=True, extra_headers={"X-Test": "works"},
        extra_body={"extension": "test"},
    )
    chunks = [chunk async for chunk in require_text_stream(answer)]
    assert chunks[-1].choices[0].finish_reason == text.FINISH_REASON


def test_chat_stream_system_prompt() -> None:
    with closing(text.TextServer()) as server:
        router = text_router(server, {
            "model": f"openai/{text.CHAT_MODEL}",
            "litellm_system_prompt": "be nice",
            "supports_system_message": True,
        })
        asyncio.run(text_parts(router))
        (sent,) = server.calls
    assert sent["body"]["messages"] == [
        {"role": "system", "content": "be nice"},
        {"role": "user", "content": "hello"},
    ]


def test_chat_stream_obfuscation() -> None:
    options: dict[str, JsonValue] = {"include_usage": True, "include_obfuscation": False}
    with closing(text.TextServer()) as server:
        server.RequestHandlerClass = ChatUsageHandler
        router = text_router(server, {
            "model": f"openai/{text.CHAT_MODEL}",
            "stream_options": options,
        })
        asyncio.run(check_extended_options(router, options))
        (sent,) = server.calls
    assert sent["body"]["stream_options"] == options


async def check_extended_options(router: RouterEndpoints, options: dict[str, JsonValue]) -> None:
    answer = await router.atext_completion("public", "hello", stream=True)
    stream = require_text_stream(answer)
    assert stream.stream_options == options
    chunks = [chunk async for chunk in stream.completion_stream]
    report = chunks[-1].model_dump()
    assert report["service_tier"] == "priority"
    usage = Usage.model_validate(report["usage"])
    assert usage.total_tokens == text.TOTAL_TOKENS


async def check_stream_options(
    server: text.TextServer, model: str, *, override: bool | None,
) -> None:
    params: dict[str, JsonValue] = {
        "model": f"openai/{model}",
        "stream_options": {"include_usage": True},
        "temperature": 1,
    }
    router = text_router(server, params)
    expected = {"include_usage": override is not False}
    if override is None:
        answer = await router.atext_completion("public", "hello", stream=True, temperature=0)
    else:
        answer = await router.atext_completion(
            "public", "hello", stream=True, temperature=0,
            stream_options={"include_usage": override},
        )
    stream = require_text_stream(answer)
    assert stream.stream_options == expected
    chunks = [chunk async for chunk in stream]
    if model == text.CHAT_MODEL:
        reasons = [chunk.choices[0].finish_reason for chunk in chunks]
        assert chunks[0].choices[0].text == "hi"
        assert reasons == (
            [None, text.FINISH_REASON] if override is False else [None, text.FINISH_REASON, None]
        )
        reports = [i for i, chunk in enumerate(chunks) if chunk.usage and chunk.usage.total_tokens]
        assert reports == ([] if override is False else [2])
    assert all(chunk.usage is None or chunk.usage.total_tokens == 0 for chunk in chunks[:-1])
    usage = chunks[-1].usage
    total = text.TOTAL_TOKENS if override is not False else 0
    assert (0 if usage is None else usage.total_tokens) == total
    (sent,) = server.calls
    assert sent["body"]["stream"] is True
    assert sent["body"]["temperature"] == 0
    assert sent["body"]["stream_options"] == expected


def require_text_stream(answer: Answer) -> TextCompletionStreamWrapper:
    match answer:
        case TextCompletionStreamWrapper():
            return answer
        case object():
            pytest.fail("expected a text stream")


def text_router(server: text.TextServer, params: dict[str, JsonValue]) -> RouterEndpoints:
    deployment: dict[str, JsonValue] = {
        "model_name": "public",
        "model_info": {"id": "east"},
        "litellm_params": {
            "model": f"openai/{text.TEXT_MODEL}",
            "api_key": text.GOOD_KEY,
            "api_base": server.url,
            **params,
        },
    }
    settings: dict[str, JsonValue] = {"model_list": [deployment], "num_retries": 0}
    return RouterEndpoints(NativeRouterEndpoints(NativeRouter(json.dumps(settings), TOOL_CALLS)))


def test_deployment_response() -> None:
    with closing(text.TextServer()) as server:
        router = text_router(server, {"complete_response": True})
        answer = asyncio.run(router.atext_completion("public", "hello", stream=True))
        match answer:
            case TextCompletionResponse(choices=[choice]):
                assert choice.text == "".join(f"hello {part}" for part in text.STREAM_PARTS)
            case object():
                pytest.fail("expected the assembled text response")


def test_stream_credential_id() -> None:
    with closing(text.TextServer()) as server:
        router = text_router(server, {})
        asyncio.run(check_credential_identity(router))


async def check_credential_identity(router: RouterEndpoints) -> None:
    configured = await router.atext_completion("public", "hello", stream=True)
    match configured:
        case TextCompletionStreamWrapper(_hidden_params=hidden) as stream:
            assert hidden["model_id"] == "east"
            await stream.aclose()
        case object():
            pytest.fail("expected a text stream")
    first = await credential_id(router, "sk-override")
    assert first != "east"
    assert await credential_id(router, "sk-override") == first
    second = await credential_id(router, "sk-different")
    assert second not in ("east", first)


async def credential_id(router: RouterEndpoints, key: str) -> JsonValue:
    answer = await router.atext_completion("public", "hello", stream=True, api_key=key)
    match answer:
        case TextCompletionStreamWrapper(_hidden_params=hidden) as stream:
            await stream.aclose()
            return hidden["model_id"]
        case object():
            pytest.fail("expected a text stream")


def test_complete_override() -> None:
    with closing(text.TextServer()) as server:
        router = text_router(server, {"complete_response": True})
        assert asyncio.run(text_parts(router)) == [f"hello {part}" for part in text.STREAM_PARTS]


async def text_parts(router: RouterEndpoints) -> list[str]:
    answer = await router.atext_completion("public", "hello", stream=True, complete_response=False)
    stream = require_text_stream(answer)
    parts = [chunk.choices[0].text async for chunk in stream]
    match stream:
        case TextCompletionStreamWrapper(_hidden_params=hidden):
            assert "usage" not in hidden
    return [part for part in parts if part]


class LateUsageServer(text.TextServer):
    def __init__(self) -> None:
        self.release = Event()
        super().__init__()
        self.RequestHandlerClass = LateUsageHandler


class LateUsageHandler(UsageHandler):
    @override
    def text_stream(self, prompts: list[str]) -> None:
        self.send_choices(
            text.text_frame(0, prompts[0], None), text.text_frame(0, "", text.FINISH_REASON),
        )
        match self.owner:
            case LateUsageServer(release=release):
                if not release.wait(timeout=10):
                    return
            case text.TextServer():
                raise AssertionError("LateUsageHandler requires a LateUsageServer")
        report = text.usage_frame()
        report["usage"] = {
            "prompt_tokens": 3, "completion_tokens": 9, "total_tokens": 12,
            "completion_tokens_details": {"reasoning_tokens": REASONING_TOKENS}, "cost": 0.25,
        }
        self.finish_with_usage(report)


def test_finish_before_late_usage() -> None:
    with closing(LateUsageServer()) as server:
        asyncio.run(check_late_usage(server))


async def check_late_usage(server: LateUsageServer) -> None:
    router = text_router(server, {})
    answer = await router.atext_completion("public", "hello", stream=True)
    stream = require_text_stream(answer).completion_stream
    try:
        async with asyncio.timeout(5):
            delta = await anext(stream)
            assert delta.choices[0].delta.content == "hello"
            finish = await anext(stream)
            assert finish.choices[0].finish_reason == text.FINISH_REASON
            match finish:
                case ModelResponseStream(_hidden_params=provisional):
                    assert "usage" in provisional
    finally:
        server.release.set()
    with pytest.raises(StopAsyncIteration):
        await anext(stream)
    match finish:
        case ModelResponseStream(_hidden_params=hidden):
            usage = Usage.model_validate(hidden["usage"])
            assert (usage.prompt_tokens, usage.completion_tokens, usage.total_tokens) == (3, 9, 12)
            assert usage.completion_tokens_details is not None
            assert usage.completion_tokens_details.reasoning_tokens == REASONING_TOKENS
            assert usage.cost == pytest.approx(0.25)


class OpeningErrorHandler(text.TextHandler):
    @override
    def reply(self, status: int, payload: dict[str, JsonValue]) -> None:
        rejected = self.headers.get("Authorization")
        if rejected is None or not rejected.startswith("Bearer sk-rejected-"):
            super().reply(status, payload)
            return
        code = int(rejected.rsplit("-", 1)[1])
        body = b'{"error":{"message":"provider rejected request"}}'
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Retry-After", "7")
        self.send_header("X-Vendor", "vendor")
        self.end_headers()
        self.wfile.write(body)


@runtime_checkable
class HasErrorHeaders(Protocol):
    headers: Mapping[str, str] | None


@pytest.mark.parametrize(("status", "error_type"), [
    (HTTPStatus.TOO_MANY_REQUESTS, RateLimitError),
    (HTTPStatus.INTERNAL_SERVER_ERROR, InternalServerError),
    (HTTPStatus.BAD_GATEWAY, BadGatewayError),
    (HTTPStatus.SERVICE_UNAVAILABLE, ServiceUnavailableError),
])
def test_opening_error_headers(status: HTTPStatus, error_type: type[APIStatusError]) -> None:
    with closing(text.TextServer()) as server:
        server.RequestHandlerClass = OpeningErrorHandler
        router = text_router(server, {"api_key": f"sk-rejected-{status.value}"})
        error = asyncio.run(read_opening_error(router, error_type))
        assert len(server.calls) == 1
    assert error.status_code == status
    assert error.response is not None
    assert error.response.headers["retry-after"] == "7"
    assert error.response.headers["x-vendor"] == "vendor"
    match error:
        case HasErrorHeaders(headers=headers) if headers is not None:
            assert "x-vendor" not in {name.lower() for name in headers}
        case APIStatusError():
            pass


async def read_opening_error(
    router: RouterEndpoints, error_type: type[APIStatusError],
) -> APIStatusError:
    answer = await router.atext_completion("public", "hello", stream=True, max_retries=0)
    stream = require_text_stream(answer)
    with pytest.raises(error_type, match="provider rejected request") as raised:
        await anext(stream)
    return raised.value
