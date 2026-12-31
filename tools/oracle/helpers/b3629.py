import asyncio
from collections.abc import Callable
from typing import Literal, TypeAlias, TypedDict, Unpack

import litellm
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.pass_through_endpoints import llm_passthrough_endpoints as endpoint_module
from litellm.types.llms.vertex_ai import VERTEX_CREDENTIALS_TYPES
from starlette.types import Message, Scope
from starlette.websockets import WebSocket


class SuffixCall(TypedDict):
    function: Literal["publisher_model_suffix"]
    model: str


class RewriterCall(TypedDict):
    function: Literal["setup_rewriter"]
    project: str
    location: str
    setup_model: str


class HeaderPair(TypedDict):
    name: str
    value: str


class UpstreamCall(TypedDict):
    function: Literal["upstream"]
    vertex_project: str
    vertex_location: str
    token: str
    headers: list[HeaderPair]


class Upstream(TypedDict):
    target: str
    headers: dict[str, str]


class RelayCall(TypedDict):
    websocket: WebSocket
    target: str
    custom_headers: dict[str, str]
    user_api_key_dict: UserAPIKeyAuth
    forward_headers: bool | None
    endpoint: str | None
    accept_websocket: bool
    setup_model_rewriter: Callable[[str], str] | None


Input: TypeAlias = SuffixCall | RewriterCall | UpstreamCall


def rewritten(call: RewriterCall) -> str | None:
    rewriter = endpoint_module._build_vertex_live_setup_model_rewriter(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3588-L3609
        call["project"], call["location"], None
    )
    if rewriter is None:
        return None
    return rewriter(call["setup_model"])


class Connect:
    async def __call__(self) -> Message:
        return {"type": "websocket.connect"}


class DiscardSend:
    async def __call__(self, _message: Message) -> None:
        pass


class Tokens:
    def __init__(self, token: str) -> None:
        self.token = token

    async def __call__(
        self, credentials: VERTEX_CREDENTIALS_TYPES | None, project_id: str | None
    ) -> tuple[str, str]:
        del credentials
        if project_id is None:
            raise ValueError("the case names a vertex_project")
        return self.token, project_id


class Relay:
    def __init__(self) -> None:
        self.seen: list[Upstream] = []

    async def __call__(self, **call: Unpack[RelayCall]) -> None:
        self.seen.append({"target": call["target"], "headers": call["custom_headers"]})


async def live_route(call: UpstreamCall) -> None:
    pairs = [
        (pair["name"].encode("latin-1"), pair["value"].encode("latin-1"))
        for pair in call["headers"]
    ]
    scope: Scope = {"type": "websocket", "path": "/vertex_ai/live", "headers": pairs}
    await endpoint_module.vertex_ai_live_websocket_passthrough(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3635-L3641
        WebSocket(scope, Connect(), DiscardSend()),
        vertex_project=call["vertex_project"],
        vertex_location=call["vertex_location"],
        user_api_key_dict=UserAPIKeyAuth(),
    )


def upstream(call: UpstreamCall) -> Upstream:
    relay = Relay()
    base = endpoint_module.vertex_llm_base
    previous_relay = endpoint_module.websocket_passthrough_request  # type: ignore[misc, attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2311-L2321
    previous_tokens = base.get_access_token_async
    endpoint_module.websocket_passthrough_request = relay  # type: ignore[assignment, attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2311-L2321
    base.get_access_token_async = Tokens(call["token"])  # type: ignore[method-assign]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/vertex_ai/vertex_llm_base.py#L993-L997
    try:
        asyncio.run(live_route(call))
    finally:
        endpoint_module.websocket_passthrough_request = previous_relay  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2311-L2321
        base.get_access_token_async = previous_tokens  # type: ignore[method-assign]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/llms/vertex_ai/vertex_llm_base.py#L993-L997
    return relay.seen[0]


def run(input_value: Input) -> str | None | Upstream:
    litellm.suppress_debug_info = True
    match input_value["function"]:
        case "publisher_model_suffix":
            return endpoint_module._vertex_publisher_model_suffix(input_value["model"])  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/llm_passthrough_endpoints.py#L3538-L3548
        case "setup_rewriter":
            return rewritten(input_value)
        case "upstream":
            return upstream(input_value)
