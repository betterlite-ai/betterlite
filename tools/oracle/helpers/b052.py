import asyncio
import sys
from collections.abc import Mapping
from contextlib import redirect_stdout
from typing import cast

from fastapi import HTTPException
from pydantic import JsonValue
from starlette.datastructures import Headers, URL
from starlette.exceptions import WebSocketException
from starlette.requests import Request
from starlette.types import Message, Receive, Scope, Send
from starlette.websockets import WebSocket
from typing_extensions import NotRequired, TypedDict

import litellm
from litellm.caching.in_memory_cache import InMemoryCache
from litellm.proxy import proxy_server
from litellm.proxy._types import ProxyException
from litellm.proxy.auth import user_api_key_auth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.middleware.prometheus_auth_middleware import PrometheusAuthMiddleware
from litellm.proxy.utils import PrismaClient


class Scenario(TypedDict):
    mode: str
    master_key: str | None
    allow_user_auth: bool
    metrics_required: bool
    has_database: bool
    method: str
    path: str
    headers: dict[str, str]
    body: str
    model: str | None
    litellm_key_header_name: NotRequired[str]


class Input(TypedDict):
    scenarios: list[Scenario]


class Observed(TypedDict):
    outcome: str
    status: NotRequired[int]
    close: NotRequired[int]


class Output(TypedDict):
    scenarios: list[Observed]


class GeneralSettings(TypedDict):
    allow_user_auth: bool
    litellm_key_header_name: NotRequired[str]


class Database:
    async def get_data(self, token: str, table_name: str, **_kwargs: JsonValue) -> JsonValue:
        del token, table_name, _kwargs
        return None


class Body:
    def __init__(self, payload: bytes) -> None:
        self.payload = payload

    async def __call__(self) -> Message:
        return {"type": "http.request", "body": self.payload, "more_body": False}


class Reached:
    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        del scope, receive, send


class Recorder:
    def __init__(self) -> None:
        self.status: int | None = None

    async def __call__(
        self,
        message: Mapping[
            str,
            int | str | bytes | bool | None | list[bytes] | list[tuple[bytes, bytes]],
        ],
    ) -> None:
        if message["type"] == "http.response.start":
            self.status = cast(int, message["status"])  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/middleware/prometheus_auth_middleware.py#L85-L93


class Socket:
    def __init__(self, scope: Scope) -> None:
        self.scope = scope
        self.headers = Headers(scope=scope)
        self.url = URL(scope=scope)
        self.close_code: int | None = None

    async def close(self, code: int = 1000, reason: str | None = None) -> None:
        del reason
        self.close_code = code


async def http(scenario: Scenario) -> Observed:
    headers = [(name.encode(), value.encode()) for name, value in scenario["headers"].items()]
    scope: Scope = {
        "type": "http",
        "method": scenario["method"],
        "path": scenario["path"],
        "headers": headers,
        "query_string": b"",
    }
    body = Body(scenario["body"].encode())
    path = scenario["path"]
    if path == "/metrics" or path.startswith("/metrics/"):
        recorder = Recorder()
        middleware = PrometheusAuthMiddleware(Reached())
        await middleware(scope, body, recorder)
        if recorder.status is None:
            return {"outcome": "allowed"}
        return {"outcome": "denied", "status": recorder.status}
    request = Request(scope=scope, receive=body)
    try:
        await user_api_key_auth.user_api_key_auth(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3432-L3441
            request=request,
            api_key=cast(str, request.headers.get("authorization")),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L3435-L3441
        )
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325-L4341
        return {"outcome": "denied", "status": int(error.code)}
    return {"outcome": "allowed"}


async def websocket(scenario: Scenario) -> Observed:
    headers = [(name.encode(), value.encode()) for name, value in scenario["headers"].items()]
    scope: Scope = {
        "type": "websocket",
        "path": scenario["path"],
        "headers": headers,
        "query_string": b"",
    }
    socket = Socket(scope)
    try:
        await user_api_key_auth.user_api_key_auth_websocket_for_model(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L644-L707
            websocket=cast(WebSocket, socket),  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L648
            model=scenario["model"],
        )
    except WebSocketException as error:
        return {"outcome": "denied", "close": error.code}
    except HTTPException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/user_api_key_auth.py#L689-L707
        if socket.close_code is None:
            return {"outcome": "denied", "status": error.status_code}
        return {"outcome": "denied", "status": error.status_code, "close": socket.close_code}
    return {"outcome": "allowed"}


async def observe(scenario: Scenario) -> Observed:
    proxy_server.master_key = scenario["master_key"]
    general_settings: GeneralSettings = {
        "allow_user_auth": scenario["allow_user_auth"]
    }
    if "litellm_key_header_name" in scenario:
        general_settings["litellm_key_header_name"] = scenario["litellm_key_header_name"]
    proxy_server.general_settings = general_settings  # type: ignore[assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2596
    proxy_server.user_api_key_cache = UserApiKeyCache(in_memory_cache=InMemoryCache())
    proxy_server.prisma_client = (
        cast(PrismaClient | None, Database()) if scenario["has_database"] else None  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/utils.py#L4395-L4400
    )
    litellm.require_auth_for_metrics_endpoint = scenario["metrics_required"]
    if scenario["mode"] == "websocket":
        return await websocket(scenario)
    return await http(scenario)


def run(input_value: Input) -> Output:
    # LiteLLM writes debug records to stdout, which carries the helper's answer
    with redirect_stdout(sys.stderr):
        answers = [asyncio.run(observe(scenario)) for scenario in input_value["scenarios"]]
    return {"scenarios": answers}
