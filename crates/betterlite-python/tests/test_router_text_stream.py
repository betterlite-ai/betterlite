import asyncio
import json
from contextlib import closing
from http import HTTPStatus
from typing import TypeAlias

import pytest
import test_text_completion as text
from pydantic import JsonValue

from betterlite._native import NativeRouter, NativeRouterEndpoints
from betterlite._router.endpoints import RouterEndpoints
from betterlite._text.stream import TextCompletionStreamWrapper
from betterlite._tool_calls import TOOL_CALLS
from betterlite.exceptions import (
    BadGatewayError,
    InternalServerError,
    RateLimitError,
    ServiceUnavailableError,
)
from betterlite.types.utils import TextCompletionResponse


OpeningError: TypeAlias = (
    BadGatewayError | InternalServerError | RateLimitError | ServiceUnavailableError
)


@pytest.mark.parametrize("override", [True, False, None])
def test_deployment_stream_options(*, override: bool | None) -> None:
    with closing(text.TextServer()) as server:
        asyncio.run(check_stream_options(server, override=override))


async def check_stream_options(server: text.TextServer, *, override: bool | None) -> None:
    params: dict[str, JsonValue] = {"stream_options": {"include_usage": True}}
    router = text_router(server, params)
    expected = {"include_usage": override is not False}
    if override is None:
        answer = await router.atext_completion("public", "hello", stream=True)
    else:
        answer = await router.atext_completion(
            "public", "hello", stream=True, stream_options={"include_usage": override},
        )
    match answer:
        case TextCompletionStreamWrapper(stream_options=options) as stream:
            assert options == expected
            chunks = [chunk async for chunk in stream]
            usage = chunks[-1].usage
            total = text.TOTAL_TOKENS if override is not False else 0
            assert (0 if usage is None else usage.total_tokens) == total
        case object():
            pytest.fail("expected a text stream")
    (sent,) = server.calls
    assert sent["body"]["stream_options"] == expected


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
    match answer:
        case TextCompletionStreamWrapper() as stream:
            parts = [chunk.choices[0].text async for chunk in stream]
            match stream:
                case TextCompletionStreamWrapper(_hidden_params=hidden):
                    assert "usage" not in hidden
            return [part for part in parts if part]
        case object():
            pytest.fail("expected a text stream")


def opening_error_reply(
    handler: text.TextHandler, _status: int, _payload: dict[str, JsonValue],
) -> None:
    authorization = handler.headers.get("Authorization")
    assert authorization is not None
    status = int(authorization.rsplit("-", 1)[1])
    body = b'{"error":{"message":"provider rejected request"}}'
    handler.send_response(status)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(body)))
    handler.send_header("Retry-After", "7")
    handler.send_header("X-Vendor", "vendor")
    handler.end_headers()
    handler.wfile.write(body)


@pytest.mark.parametrize(("status", "error_type"), [
    (HTTPStatus.TOO_MANY_REQUESTS, RateLimitError),
    (HTTPStatus.INTERNAL_SERVER_ERROR, InternalServerError),
    (HTTPStatus.BAD_GATEWAY, BadGatewayError),
    (HTTPStatus.SERVICE_UNAVAILABLE, ServiceUnavailableError),
])
def test_opening_error_headers(
    monkeypatch: pytest.MonkeyPatch, status: HTTPStatus, error_type: type[OpeningError],
) -> None:
    monkeypatch.setattr(text.TextHandler, "reply", opening_error_reply)
    with closing(text.TextServer()) as server:
        router = text_router(server, {"api_key": f"sk-rejected-{status.value}"})
        asyncio.run(check_opening_error(router, status, error_type))
        assert len(server.calls) == 1


async def check_opening_error(
    router: RouterEndpoints, status: HTTPStatus, error_type: type[OpeningError],
) -> None:
    answer = await router.atext_completion("public", "hello", stream=True, max_retries=0)
    match answer:
        case TextCompletionStreamWrapper() as stream:
            with pytest.raises(error_type, match="provider rejected request") as raised:
                await anext(stream)
        case object():
            pytest.fail("expected a text stream")
    error = raised.value
    assert error.status_code == status
    assert error.response is not None
    assert error.response.headers["retry-after"] == "7"
    assert error.response.headers["x-vendor"] == "vendor"
    match error:
        case RateLimitError(headers=headers):
            if headers is not None:
                assert "x-vendor" not in {name.lower() for name in headers}
        case BadGatewayError() | InternalServerError() | ServiceUnavailableError():
            pass
