import asyncio
import json
from contextlib import closing
from http import HTTPStatus
from threading import Event
from typing import ClassVar, Final, TypedDict

import pytest
import test_text_completion as text
from httpx2 import Headers
from pydantic import BaseModel, ConfigDict, Field, JsonValue
from typing_extensions import override

import betterlite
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
SERVER_ERROR: Final = "The server had an error processing your request."
BAD_TOKENS: Final = "invalid_request_error: max_tokens too large"
REJECTED: Final = "provider rejected request"
ADJUSTED_USAGE: Final[dict[str, JsonValue]] = {
    "prompt_tokens": 3, "completion_tokens": 9, "total_tokens": 12,
}


class StreamMetadata(BaseModel):
    model_config = ConfigDict(from_attributes=True)
    hidden: dict[str, JsonValue] = Field(alias="_hidden_params")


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
        report = dict(text.USAGE_FRAME)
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


@pytest.mark.parametrize(("frame", "parts", "message"), [
    ({"error": {"message": "unavailable", "code": 503}}, [], "unavailable"),
    ({"error": {"message": "provider failed", "code": 400}}, ["hi", " there"], "provider failed"),
    (text.chat_frame(None, "error"), ["hi"], "finish_reason: error"),
])
def test_chat_stream_failure(frame: dict[str, JsonValue], parts: list[str], message: str) -> None:
    frames = [text.chat_frame(part, None) for part in parts]
    with closing(ChatFailureServer([*frames, frame])) as server:
        error = asyncio.run(read_chat_failure(server, parts))
        assert len(server.calls) == 1
    assert message in str(error)


async def read_chat_failure(server: ChatFailureServer, parts: list[str]) -> MidStreamFallbackError:
    stream = await chat_failure_stream(server)
    for part in parts:
        chunk = await anext(stream)
        assert chunk.choices[0].text == part
    with pytest.raises(MidStreamFallbackError) as raised:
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
    assert Headers(sent["headers"]).get("X-Test") == "works"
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
        "input_cost_per_token": 0.1, "output_cost_per_token": 0.2,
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
    if override is not False:
        assert usage is not None
        assert usage.cost == pytest.approx(0.4)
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
    stream = require_text_stream(configured)
    assert StreamMetadata.model_validate(stream).hidden["model_id"] == "east"
    await stream.aclose()
    first = await credential_id(router, "sk-override")
    assert first != "east"
    assert await credential_id(router, "sk-override") == first
    second = await credential_id(router, "sk-different")
    assert second not in ("east", first)


async def credential_id(router: RouterEndpoints, key: str) -> JsonValue:
    answer = await router.atext_completion("public", "hello", stream=True, api_key=key)
    stream = require_text_stream(answer)
    hidden = StreamMetadata.model_validate(stream).hidden
    await stream.aclose()
    return hidden["model_id"]


def test_complete_override() -> None:
    with closing(text.TextServer()) as server:
        router = text_router(server, {"complete_response": True})
        assert asyncio.run(text_parts(router)) == [f"hello {part}" for part in text.STREAM_PARTS]


async def text_parts(router: RouterEndpoints) -> list[str]:
    answer = await router.atext_completion("public", "hello", stream=True, complete_response=False)
    stream = require_text_stream(answer)
    parts = [chunk.choices[0].text async for chunk in stream]
    assert "usage" not in StreamMetadata.model_validate(stream).hidden
    return [part for part in parts if part]


@pytest.mark.parametrize(("failure", "parts", "message"), [
    ("Rate limit reached", ("hi",), "Rate limit reached"),
    ("unexpected tail", ("Rate limit reached",) * 110, "repeating the same chunk"),
])
def test_text_rate_limit(failure: str, parts: tuple[str, ...], message: str) -> None:
    with closing(text.TextServer(failure, *parts)) as server:
        router = text_router(server, {})
        with pytest.raises(RateLimitError, match=message) as raised:
            asyncio.run(text_parts(router))
    error = raised.value
    assert error.status_code == HTTPStatus.TOO_MANY_REQUESTS
    assert error.body is None
    assert (error.type, error.code) == ("throttling_error", "429")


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
        report = dict(text.USAGE_FRAME)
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


class OpeningErrorServer(text.TextServer):
    def __init__(self, sent: JsonValue) -> None:
        super().__init__()
        self.RequestHandlerClass = OpeningErrorHandler
        OpeningErrorHandler.rejection = json.dumps(sent).encode()


class OpeningErrorHandler(text.TextHandler):
    rejection: ClassVar[bytes]

    @override
    def reply(self, status: int, encoded: bytes) -> None:
        rejected = self.headers.get("Authorization")
        if rejected is None or not rejected.startswith("Bearer sk-rejected-"):
            super().reply(status, encoded)
            return
        self.send_response(int(rejected.rsplit("-", 1)[1]))
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(self.rejection)))
        self.send_header("Retry-After", "7")
        self.send_header("X-Vendor", "vendor")
        self.end_headers()
        self.wfile.write(self.rejection)


class ErrorHeaders(BaseModel):
    headers: dict[str, str] | None = None


@pytest.mark.parametrize(("status", "error_type"), [
    (HTTPStatus.BAD_REQUEST, BadRequestError),
    (HTTPStatus.TOO_MANY_REQUESTS, RateLimitError),
    (HTTPStatus.INTERNAL_SERVER_ERROR, InternalServerError),
    (HTTPStatus.BAD_GATEWAY, BadGatewayError),
    (HTTPStatus.SERVICE_UNAVAILABLE, ServiceUnavailableError),
])
def test_opening_error_headers(status: HTTPStatus, error_type: type[APIStatusError]) -> None:
    with closing(OpeningErrorServer({"error": {"message": REJECTED, "code": "sse:400"}})) as server:
        router = text_router(server, {"api_key": f"sk-rejected-{status.value}"})
        error = asyncio.run(read_opening_error(router, error_type))
        assert len(server.calls) == 1
    assert error.status_code == status
    assert error.response is not None
    assert error.response.headers["retry-after"] == "7"
    assert error.response.headers["x-vendor"] == "vendor"
    headers = ErrorHeaders.model_validate(error, from_attributes=True).headers
    if headers is not None:
        assert "x-vendor" not in {name.lower() for name in headers}


async def read_opening_error(
    router: RouterEndpoints, error_type: type[APIStatusError], message: str | None = REJECTED,
) -> APIStatusError:
    answer = await router.atext_completion("public", "hello", stream=True, max_retries=0)
    stream = require_text_stream(answer)
    with pytest.raises(error_type, match=message) as raised:
        await anext(stream)
    return raised.value


def opening_error(
    sent: JsonValue, status: HTTPStatus, error_type: type[APIStatusError], message: str | None,
) -> APIStatusError:
    with closing(OpeningErrorServer(sent)) as server:
        router = text_router(server, {"api_key": f"sk-rejected-{status.value}"})
        return asyncio.run(read_opening_error(router, error_type, message))


@pytest.mark.parametrize("code", ["sse:400", "\u0000sse-json:400", 400, "400"])
def test_text_literal_error_code(code: JsonValue) -> None:
    sent: dict[str, JsonValue] = {"message": REJECTED, "code": code}
    error = opening_error({"error": sent}, HTTPStatus.BAD_REQUEST, BadRequestError, REJECTED)
    assert error.status_code == HTTPStatus.BAD_REQUEST
    assert json.dumps(error.code) == json.dumps(code)
    assert error.body == sent


@pytest.mark.parametrize("sent", [{"error": None}, None], ids=["error_member", "whole_body"])
def test_null_error_body(sent: JsonValue) -> None:
    error = opening_error(sent, HTTPStatus.INTERNAL_SERVER_ERROR, InternalServerError, None)
    match error:
        case InternalServerError(status_code=500, body=None, code=None, type=kind):
            assert kind == "internal_server_error"
        case object():
            pytest.fail("expected an InternalServerError without a body")


def test_chat_server_error_code() -> None:
    failure: dict[str, JsonValue] = {"error": {"message": SERVER_ERROR, "code": "server_error"}}
    with closing(ChatFailureServer([failure])) as server:
        error = asyncio.run(read_chat_failure(server, []))
    assert error.status_code == HTTPStatus.INTERNAL_SERVER_ERROR
    assert (error.generated_content, error.is_pre_first_chunk) == ("", True)
    match error.original_exception:
        case InternalServerError(status_code=status, code=code, body=body):
            assert status == HTTPStatus.INTERNAL_SERVER_ERROR
            assert code == "server_error"
            assert body == failure["error"]
        case object():
            pytest.fail("expected an InternalServerError cause")


@pytest.mark.parametrize(("parts", "first"), [([], True), (["hi"], False)])
def test_chat_rate_limit_cause(parts: list[str], *, first: bool) -> None:
    frames = [text.chat_frame(part, None) for part in parts]
    failure: dict[str, JsonValue] = {"error": {
        "message": "Rate limit reached", "type": "rate_limit_error", "code": "over_quota",
    }}
    with closing(ChatFailureServer([*frames, failure])) as server:
        error = asyncio.run(read_chat_failure(server, parts))
    assert error.status_code == HTTPStatus.TOO_MANY_REQUESTS
    assert error.response is not None
    assert error.response.status_code == HTTPStatus.TOO_MANY_REQUESTS
    assert (error.generated_content, error.is_pre_first_chunk) == ("".join(parts), first)
    match error.original_exception:
        case RateLimitError(status_code=status, body=body, code=code, type=kind):
            assert status == HTTPStatus.TOO_MANY_REQUESTS
            assert body == failure["error"]
            assert (code, kind) == ("429", "throttling_error")
        case object():
            pytest.fail("expected a RateLimitError cause")


@pytest.mark.parametrize("code", [400, "400", "\u0000sse-json:400"])
def test_chat_bad_request_fields(code: int | str) -> None:
    failure: dict[str, JsonValue] = {"error": {
        "message": BAD_TOKENS, "type": "invalid_request_error", "param": "max_tokens", "code": code,
    }}
    with closing(ChatFailureServer([failure])) as server:
        error = asyncio.run(read_bad_request(server))
        assert len(server.calls) == 1
    assert error.status_code == HTTPStatus.BAD_REQUEST
    assert (error.type, error.param) == ("invalid_request_error", "max_tokens")
    assert json.dumps(error.code) == json.dumps(code)
    assert error.body == failure["error"]


async def read_bad_request(server: ChatFailureServer) -> BadRequestError:
    stream = await chat_failure_stream(server)
    with pytest.raises(BadRequestError, match="max_tokens too large") as raised:
        await anext(stream)
    return raised.value


class AdjustedUsageHandler(UsageHandler):
    @override
    def chat_stream(self) -> None:
        self.send_choices(text.chat_frame("hi", None), text.chat_frame(None, text.FINISH_REASON))
        report = dict(text.USAGE_FRAME)
        report.update(
            model=text.CHAT_MODEL, object="chat.completion.chunk", id=text.CHAT_ID,
            service_tier="default", usage=ADJUSTED_USAGE,
        )
        self.finish_with_usage(report)


@pytest.mark.parametrize(("rates", "expected"), [
    ({"input_cost_per_token": 0.1, "output_cost_per_token": 0.2}, 1.94),
    ({}, 0.05008775),
])
def test_text_stream_adjustments(rates: dict[str, JsonValue], expected: float) -> None:
    saved = (betterlite.cost_discount_config, betterlite.cost_margin_config)
    betterlite.cost_discount_config = {"openai": 0.1}
    betterlite.cost_margin_config = {"openai": {"fixed_amount": 0.05}}
    try:
        with closing(text.TextServer()) as server:
            server.RequestHandlerClass = AdjustedUsageHandler
            usage = asyncio.run(adjusted_usage(server, rates))
    finally:
        betterlite.cost_discount_config, betterlite.cost_margin_config = saved
    assert (usage.prompt_tokens, usage.completion_tokens) == (3, 9)
    assert usage.cost == pytest.approx(expected)


def priced_deployment(server: text.TextServer, rates: dict[str, JsonValue]) -> dict[str, JsonValue]:
    params: dict[str, JsonValue] = {
        "model": f"openai/{text.CHAT_MODEL}", "api_base": server.url, "api_key": text.GOOD_KEY,
        "stream_options": {"include_usage": True}, **rates,
    }
    return {"model_name": "public", "litellm_params": params, "model_info": {"id": "east"}}


async def final_usage(stream: TextCompletionStreamWrapper) -> Usage:
    chunks = [chunk async for chunk in stream]
    usage = chunks[-1].usage
    assert usage is not None
    return usage


async def adjusted_usage(server: text.TextServer, rates: dict[str, JsonValue]) -> Usage:
    router = Router(model_list=[priced_deployment(server, rates)], num_retries=0)
    answer = await router.atext_completion("public", "hello", stream=True)
    return await final_usage(require_text_stream(answer))


class RequestRates(TypedDict, total=False):
    input_cost_per_token: float
    output_cost_per_token: float


@pytest.mark.parametrize(("overrides", "update", "expected"), [
    ({}, {"input_cost_per_token": 0.3, "output_cost_per_token": 0.4}, 4.5),
    (
        {"input_cost_per_token": 0.3, "output_cost_per_token": 0.4},
        {"input_cost_per_token": 0.5}, 5.1,
    ),
])
def test_stream_rerated_deployment(
    overrides: RequestRates, update: dict[str, JsonValue], expected: float,
) -> None:
    with closing(text.TextServer()) as server:
        server.RequestHandlerClass = AdjustedUsageHandler
        usage = asyncio.run(updated_usage(server, overrides, update))
    assert (usage.prompt_tokens, usage.completion_tokens) == (3, 9)
    assert usage.cost == pytest.approx(expected)


async def updated_usage(
    server: text.TextServer, overrides: RequestRates, update: dict[str, JsonValue],
) -> Usage:
    low: dict[str, JsonValue] = {"input_cost_per_token": 0.1, "output_cost_per_token": 0.2}
    router = Router(model_list=[priced_deployment(server, low)], num_retries=0)
    answer = await router.atext_completion("public", "hello", stream=True, **overrides)
    stream = require_text_stream(answer)
    first = await anext(stream)
    assert first.choices[0].text == "hi"
    router.set_model_list([priced_deployment(server, update)])
    return await final_usage(stream)
