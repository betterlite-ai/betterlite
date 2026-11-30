import asyncio
import contextlib
import io
import sys
from collections.abc import Awaitable, Callable
from types import ModuleType, SimpleNamespace
from typing import Final, TypedDict, cast

import litellm
from fastapi import FastAPI, Request, Response
from litellm.proxy._types import ProxyException, UserAPIKeyAuth
from litellm.proxy.pass_through_endpoints import pass_through_endpoints as endpoints
from litellm.types.passthrough_endpoints import pass_through_endpoints as state_keys
from pydantic import JsonValue, TypeAdapter
from starlette.types import Message, Scope

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
PATH: Final = "/custom"
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
KEY: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
RELAY_FIELDS: Final = (
    "target", "custom_headers", "query_params", "default_query_params", "stream", "custom_body",
)


class Input(TypedDict):
    operation: str
    general_settings: dict[str, JsonValue]
    user_model: str | None
    temperature: float | None
    request_timeout: float | None
    model_alias_map: dict[str, str]
    aliases: dict[str, str]
    model_names: list[str]
    default_deployment: bool
    deployment_names: list[str]
    recognized: list[str]
    answer: JsonValue
    target: str
    adapter_resolves: bool
    custom_headers: dict[str, str]
    default_query_params: dict[str, str] | None
    ping_seconds: float | None
    request_body: str
    state_custom_body: JsonValue
    state_raw_body: str | None


class Body:
    def __init__(self, body: bytes) -> None: self.body = body

    async def __call__(self) -> Message: return {"type": "http.request", "body": self.body}


class Scripted(ModuleType):
    def __init__(self, input_value: Input) -> None:
        super().__init__(PROXY_MODULE)
        self.proxy_logging_obj = self.llm_router = self
        self.proxy_config = self.user_api_base = self.user_max_tokens = self.version = None
        self.general_settings = input_value["general_settings"]
        self.user_model = input_value["user_model"]
        self.user_request_timeout = input_value["request_timeout"]
        self.user_temperature = input_value["temperature"]
        self.model_names = input_value["model_names"]
        self.default_deployment = self if input_value["default_deployment"] else None
        self.pattern_router = SimpleNamespace(patterns=list[str]())
        self.deployment_names = input_value["deployment_names"]
        self.recognized = input_value["recognized"]
        self.answer = input_value["answer"]
        self.calls: list[tuple[str, dict[str, JsonValue]]] = []
        self.statuses: list[tuple[str, str]] = []
        self.failed: list[dict[str, JsonValue]] = []
        self.recorded: dict[str, JsonValue] | None = None
        self.ping: float | None = None

    def is_recognized_model(self, model: str) -> bool: return model in self.recognized

    async def update_request_status(self, *, litellm_call_id: str, status: str) -> None:
        self.statuses.append((litellm_call_id, status))

    async def add_litellm_data_to_request(
        self, *, data: dict[str, JsonValue], **_: JsonValue
    ) -> dict[str, JsonValue]: return {**data, "scripted_enrichment": True}

    async def pre_call_hook(
        self, *, data: dict[str, JsonValue], call_type: str, **_: JsonValue
    ) -> dict[str, JsonValue]: return {**data, "scripted_pre_call": call_type}

    async def post_call_failure_hook(
        self, *, request_data: dict[str, JsonValue], **_: JsonValue
    ) -> None: self.failed.append(request_data)

    async def aadapter_completion(self, **data: JsonValue) -> Response:
        route = "router_deployment" if "specific_deployment" in data else "router"
        data.pop("specific_deployment", None)
        self.calls.append((route, data))
        return self.reply()

    async def direct(self, **data: JsonValue) -> Response:
        self.calls.append(("direct", data))
        return self.reply()

    async def relay(self, request: Request, **recorded: JsonValue) -> Response:
        kept = {name: recorded[name] for name in RELAY_FIELDS}
        kept["body"] = (await request.body()).decode()
        self.recorded = kept
        return Response(content="upstream", status_code=200)

    async def open_sse(
        self, produced: Awaitable[Response], ping_interval_seconds: float | None
    ) -> Response:
        self.ping = ping_interval_seconds
        return await produced

    def reply(self) -> Response: return Response(JSON.dump_json(self.answer), status_code=200)


def build_request(input_value: Input, held: dict[str, JsonValue]) -> Request:
    scope: Scope = {"type": "http", "method": "POST", "path": PATH, "query_string": b""}
    scope["state"] = held
    headers = [(b"content-type", b"application/json"), (b"x-litellm-call-id", b"b3615-call")]
    scope["headers"] = headers
    return Request(scope, Body(input_value["request_body"].encode()))


def build_key(aliases: dict[str, str]) -> UserAPIKeyAuth:
    fields = {"api_key": "sk-oracle", "user_id": "user-oracle", "aliases": aliases}
    return KEY.validate_python(fields)


async def chat(input_value: Input) -> JsonValue:
    scripted = Scripted(input_value)
    sys.modules[PROXY_MODULE] = scripted
    litellm.model_alias_map = input_value["model_alias_map"]
    litellm.aadapter_completion = scripted.direct  # type: ignore[assignment]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/main.py#L7698
    call = cast(Callable[..., Awaitable[Response]], endpoints.chat_completion_pass_through_endpoint)  # type: ignore[misc, explicit-any]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L222
    response: Response | None = None
    error: JsonValue = None
    try:
        response = await call(
            fastapi_response=Response(),
            request=build_request(input_value, {}),
            adapter_id="adapter-id",
            user_api_key_dict=build_key(input_value["aliases"]),
        )
    except ProxyException as raised:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        error = JSON.validate_python({  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
            "message": raised.message, "type": raised.type, "param": raised.param,
            "code": raised.code, "headers": raised.headers,
        })
    await asyncio.sleep(0)
    route_name: str | None = None
    recorded = scripted.failed[0] if scripted.failed else None
    if scripted.calls:
        route_name, recorded = scripted.calls[0]
    data = None if recorded is None else {**recorded, "adapter_id": "adapter-id"}
    status = list(scripted.statuses[0]) if scripted.statuses else None
    return JSON.validate_python({  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L221
        "route": route_name, "data": data,
        "response": None if response is None else JSON.validate_json(bytes(response.body)),
        "status": status, "error": error,
    })


async def route(input_value: Input) -> JsonValue:
    scripted = Scripted(input_value)
    litellm.sse_keepalive_ping_interval_seconds = input_value["ping_seconds"]
    endpoints.pass_through_request = scripted.relay  # type: ignore[assignment]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L1029
    endpoints.open_sse_before_first_byte = scripted.open_sse  # type: ignore[assignment, attr-defined]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_request_processing.py#L1213
    app = FastAPI()
    endpoints.InitPassThroughEndpointHelpers.add_exact_path_route(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2957
        app=app, path=PATH, target=input_value["target"],
        custom_headers=input_value["custom_headers"], forward_headers=None, merge_query_params=None,
        dependencies=None, cost_per_request=None, endpoint_id="b3615",
        default_query_params=input_value["default_query_params"],
    )
    if input_value["adapter_resolves"]:
        return JSON.validate_python({  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2008
            "kind": "adapter", "installed": len(litellm.adapters) > 0,
            "relay": None, "ping": None, "state_after": None, "reply": None,
        })
    return await url_answer(input_value, scripted, app)


async def url_answer(input_value: Input, scripted: Scripted, app: FastAPI) -> JsonValue:
    endpoint = cast(Callable[..., Awaitable[Response]], app.routes[-1].endpoint)  # type: ignore[attr-defined, misc, explicit-any]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2937
    custom_body = input_value["state_custom_body"]
    raw_body = input_value["state_raw_body"]
    custom_key = state_keys.LITELLM_PASS_THROUGH_CUSTOM_BODY_STATE_KEY
    raw_key = state_keys.LITELLM_PASS_THROUGH_RAW_BODY_STATE_KEY
    held: dict[str, JsonValue] = {custom_key: custom_body, raw_key: raw_body}
    response = await endpoint(
        request=build_request(input_value, held), fastapi_response=Response(),
        user_api_key_dict=build_key(input_value["aliases"]),
    )
    return JSON.validate_python({  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2043
        "kind": "url", "installed": False, "relay": scripted.recorded,
        "ping": scripted.ping, "state_after": not held,
        "reply": {"status": response.status_code, "body": bytes(response.body).decode()},  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2155
    })


def run(input_value: Input) -> JsonValue:
    flow = route if input_value["operation"] == "create_route" else chat
    with contextlib.redirect_stdout(io.StringIO()):
        return asyncio.run(flow(input_value))
