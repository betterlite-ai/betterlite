import asyncio
from collections.abc import Sequence
from typing import Literal, TypeAlias, TypedDict

import httpx
import litellm
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.pass_through_endpoints import llm_passthrough_endpoints as endpoint_module
from litellm.types.utils import LlmProviders
from pydantic import JsonValue, TypeAdapter
from starlette.requests import Request
from starlette.types import Message, Scope
from starlette.websockets import WebSocket

HEADERS: TypeAdapter[dict[str, str]] = TypeAdapter(dict[str, str])


class JoinUrlInput(TypedDict):
    function: Literal["join_url"]
    base: str
    path: str
    provider: str


class AssembleHeadersInput(TypedDict):
    function: Literal["assemble_headers"]
    api_key: str | None
    path: str
    extra_headers: dict[str, str] | None


class WsRefusalInput(TypedDict):
    function: Literal["ws_refusal"]
    value: JsonValue
    allowlists: list[list[str]]


class SubprotocolInput(TypedDict):
    function: Literal["subprotocol"]
    header: str | None


class WsTargetInput(TypedDict):
    function: Literal["ws_target"]
    base: str
    endpoint: str
    query: str


Input: TypeAlias = (
    JoinUrlInput | AssembleHeadersInput | WsRefusalInput | SubprotocolInput | WsTargetInput
)


class Allowlists:
    def __init__(self, lists: list[list[str]]) -> None:
        self._lists = lists

    async def __call__(
        self, _valid_token: UserAPIKeyAuth, /
    ) -> tuple[Sequence[str], ...]:
        return tuple(tuple(entry) for entry in self._lists)


def join_url(base: str, path: str, provider: str) -> str:
    return endpoint_module._join_url_paths(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L2977-L2992
        httpx.URL(base), path, LlmProviders(provider)
    )


def assemble_headers(
    api_key: str | None, path: str, extra_headers: dict[str, str] | None
) -> dict[str, JsonValue]:
    empty_headers: list[tuple[bytes, bytes]] = []
    scope: Scope = {"type": "http", "path": path, "headers": empty_headers}
    request = Request(scope)
    headers = endpoint_module.BaseOpenAIPassThroughHandler._assemble_headers(  # type: ignore[misc]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType, reportUnknownVariableType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3298-L3310
        api_key=api_key, request=request, extra_headers=extra_headers
    )
    typed: dict[str, str] = HEADERS.validate_python(headers)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3298-L3310
    decoded: dict[str, JsonValue] = {}
    for name, value in typed.items():
        decoded[name] = value
    return decoded


async def refusal(value: JsonValue, allowlists: list[list[str]]) -> dict[str, JsonValue] | None:
    settings: dict[str, JsonValue] = {}
    if value is not None:
        settings["enable_openai_websocket_passthrough"] = value
    decided = await endpoint_module._openai_websocket_refusal(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3052-L3061
        UserAPIKeyAuth(), settings, Allowlists(allowlists)
    )
    if decided is None:
        return None
    return {"close_reason": decided.close_reason, "message": decided.message}


class Disconnect:
    async def __call__(self) -> Message:
        return {"type": "websocket.disconnect", "code": 1000}


class DiscardSend:
    async def __call__(self, _message: Message) -> None:
        pass


def subprotocol(header: str | None) -> str | None:
    pairs: list[tuple[bytes, bytes]] = (
        [] if header is None else [(b"sec-websocket-protocol", header.encode("latin-1"))]
    )
    scope: Scope = {"type": "websocket", "path": "/", "headers": pairs}
    websocket = WebSocket(scope, Disconnect(), DiscardSend())
    return endpoint_module._negotiated_websocket_subprotocol(websocket)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3096-L3102


def ws_target(base: str, endpoint: str, query: str) -> str:
    raw_path = httpx.URL(endpoint).path
    encoded_endpoint = raw_path if raw_path.startswith("/") else "/" + raw_path
    updated_url = endpoint_module._join_url_paths(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3141-L3157
        base_url=httpx.URL(base),
        path=encoded_endpoint,
        custom_llm_provider=LlmProviders.OPENAI,
    )
    wss_base = (
        "wss://" + updated_url[len("https://") :]
        if updated_url.startswith("https://")
        else "ws://" + updated_url[len("http://") :]
        if updated_url.startswith("http://")
        else updated_url
    )
    return f"{wss_base}{'&' if '?' in wss_base else '?'}{query}" if query else wss_base


def run(input_value: Input) -> dict[str, JsonValue]:
    litellm.suppress_debug_info = True
    if input_value["function"] == "join_url":
        return {
            "result": join_url(input_value["base"], input_value["path"], input_value["provider"])
        }
    if input_value["function"] == "assemble_headers":
        return {
            "result": assemble_headers(
                input_value["api_key"], input_value["path"], input_value["extra_headers"]
            )
        }
    if input_value["function"] == "ws_refusal":
        return {
            "result": asyncio.run(refusal(input_value["value"], input_value["allowlists"]))
        }
    if input_value["function"] == "subprotocol":
        return {"result": subprotocol(input_value["header"])}
    return {
        "result": ws_target(input_value["base"], input_value["endpoint"], input_value["query"])
    }
