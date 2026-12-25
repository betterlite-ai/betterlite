import asyncio
import copy
import email.message
import json
import sys
from abc import ABC, abstractmethod
from collections.abc import Mapping
from types import ModuleType
from typing import Final, NotRequired, TypedDict

from fastapi import HTTPException
from fastapi.routing import APIRoute
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.config_resolvers.settings_store import SettingsStore
from litellm.proxy.ui_crud_endpoints import proxy_setting_endpoints
from pydantic import JsonValue, TypeAdapter, ValidationError
from starlette.routing import BaseRoute
from typing_extensions import override

ALLOWED_IP_PATHS = frozenset({"/get/allowed_ips", "/add/allowed_ip", "/delete/allowed_ip"})
PROXY_MODULE = "litellm.proxy.proxy_server"
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class Input(TypedDict):
    operation: str
    body: str
    content_type: NotRequired[str]
    general_settings: dict[str, JsonValue]
    database_row: dict[str, JsonValue] | None
    config: dict[str, JsonValue]
    database_connected: bool
    store_model_in_db: bool
    user_id: str


class AuditRecord(TypedDict):
    action: str
    before: JsonValue
    after: JsonValue


class RouteView(TypedDict):
    path: str
    method: str
    tags: list[str]
    documented: bool
    authenticated: bool


class Answer(TypedDict):
    status: int
    body: JsonValue
    runtime: JsonValue
    saved: JsonValue
    audit: list[AuditRecord]
    routes: list[RouteView]


class FakePrisma:
    pass


class ProxyConfigSource(ABC):
    @abstractmethod
    async def get_config(self, config_file_path: str | None = None) -> dict[str, JsonValue]:
        ...

    @abstractmethod
    async def save_config(
        self, new_config: Mapping[str, JsonValue], *, include_env_vars: bool = False
    ) -> None:
        ...


class FakeProxyConfig(ProxyConfigSource):
    def __init__(self, config: dict[str, JsonValue]) -> None:
        super().__init__()
        self.input_config = config
        self.saved: JsonValue = None

    @override
    async def get_config(self, config_file_path: str | None = None) -> dict[str, JsonValue]:
        del config_file_path
        return copy.deepcopy(self.input_config)

    @override
    async def save_config(
        self, new_config: Mapping[str, JsonValue], *, include_env_vars: bool = False
    ) -> None:
        del include_env_vars
        self.saved = JSON.validate_python(new_config)


class AuditRecorder:
    def __init__(self) -> None:
        self.records: list[AuditRecord] = []

    async def __call__(
        self,
        param_name: str,
        action: str,
        before_value: JsonValue,
        after_value: JsonValue,
        user_api_key_dict: UserAPIKeyAuth,
    ) -> None:
        del param_name, user_api_key_dict
        self.records.append(
            {
                "action": action,
                "before": copy.deepcopy(before_value),
                "after": copy.deepcopy(after_value),
            }
        )


class FakeModule(ModuleType):
    general_settings: SettingsStore | None = None
    proxy_config: FakeProxyConfig | None = None
    prisma_client: FakePrisma | None = None
    store_model_in_db: bool = False
    create_config_audit_log: AuditRecorder | None = None


def empty_answer(status: int, body: JsonValue) -> Answer:
    return {
        "status": status,
        "body": body,
        "runtime": None,
        "saved": None,
        "audit": [],
        "routes": [],
    }


def decode_answer(body: str, content_type: str) -> Answer:
    encoded = body.encode()
    try:
        model = (
            proxy_setting_endpoints.IPAddress.model_validate_json(encoded)
            if reads_as_json(content_type)
            else proxy_setting_endpoints.IPAddress.model_validate(encoded)
        )
    except ValidationError:
        return empty_answer(422, {"detail": []})
    return empty_answer(200, {"ip": model.ip})


# fastapi/routing.py's body dispatch at the pin, with LiteLLM's strict_content_type=False
def reads_as_json(content_type: str) -> bool:
    if not content_type:
        return True
    message = email.message.Message()
    message["content-type"] = content_type
    if message.get_content_maintype() != "application":
        return False
    subtype = message.get_content_subtype()
    return subtype == "json" or subtype.endswith("+json")


def route_views(routes: list[BaseRoute]) -> list[RouteView]:
    # the module router is the route table; app.routes holds only lazy included entries
    views: list[RouteView] = []
    for route in routes:
        view = route_view(route)
        if view is not None:
            views.append(view)
    return views


def route_view(route: BaseRoute) -> RouteView | None:
    match route:
        case APIRoute():  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/ui_crud_endpoints/proxy_setting_endpoints.py#L585
            if route.path not in ALLOWED_IP_PATHS:
                return None
            methods = route.methods
            if methods is None:
                return None
            ordered = sorted(methods)
            if len(ordered) != 1:
                return None
            return {
                "path": route.path,
                "method": ordered[0],
                "tags": [str(tag) for tag in route.tags],
                "documented": route.include_in_schema,
                "authenticated": len(route.dependant.dependencies) > 0,
            }
        case BaseRoute():
            return None


def routes_answer() -> Answer:
    answer = empty_answer(200, None)
    answer["routes"] = route_views(proxy_setting_endpoints.router.routes)
    return answer


async def invoke_endpoint(input_value: Input) -> tuple[int, JsonValue]:
    user = UserAPIKeyAuth(user_id=input_value["user_id"])
    try:
        if input_value["operation"] == "get":
            result = JSON.validate_python(await proxy_setting_endpoints.get_allowed_ips())  # type: ignore[misc, no-untyped-call]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/ui_crud_endpoints/proxy_setting_endpoints.py#L591
        else:
            model = proxy_setting_endpoints.IPAddress.model_validate_json(
                input_value["body"].encode()
            )
            if input_value["operation"] == "add":
                result = JSON.validate_python(
                    await proxy_setting_endpoints.add_allowed_ip(model, user)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/ui_crud_endpoints/proxy_setting_endpoints.py#L618
                )
            else:
                result = JSON.validate_python(
                    await proxy_setting_endpoints.delete_allowed_ip(model, user)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/ui_crud_endpoints/proxy_setting_endpoints.py#L680
                )
    except HTTPException as error:  # type: ignore[misc]  # LiteLLM answers through FastAPI's http_exception_handler, which wraps the detail  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/ui_crud_endpoints/proxy_setting_endpoints.py#L692
        return error.status_code, {"detail": JSON.validate_json(json.dumps(error.detail))}
    # the handler schedules create_config_audit_log as a task; one ready step lets it record
    await asyncio.sleep(0)
    return 200, result


def observe(input_value: Input) -> Answer:
    store = SettingsStore("general_settings")
    store.load_yaml(input_value["general_settings"])
    database_row = input_value["database_row"]
    if database_row is not None:
        store.apply_db_row("general_settings", database_row)
    proxy_config = FakeProxyConfig(input_value["config"])
    recorder = AuditRecorder()
    proxy = FakeModule(PROXY_MODULE)
    proxy.general_settings = store
    proxy.proxy_config = proxy_config
    proxy.prisma_client = FakePrisma() if input_value["database_connected"] else None
    proxy.store_model_in_db = input_value["store_model_in_db"]
    proxy.create_config_audit_log = recorder
    sys.modules[PROXY_MODULE] = proxy
    status, body = asyncio.run(invoke_endpoint(input_value))
    return {
        "status": status,
        "body": body,
        "runtime": JSON.validate_python(store.get("allowed_ips")),
        "saved": JSON.validate_python(proxy_config.saved),
        "audit": recorder.records,
        "routes": [],
    }


def run(input_value: Input) -> Answer:
    if input_value["operation"] == "decode":
        content_type = input_value.get("content_type")
        if content_type is None:
            content_type = ""
        return decode_answer(input_value["body"], content_type)
    if input_value["operation"] == "routes":
        return routes_answer()
    return observe(input_value)
