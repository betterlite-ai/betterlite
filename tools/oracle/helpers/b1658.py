import asyncio
import copy
from typing import Final, TypedDict
from unittest.mock import patch

from fastapi import HTTPException
from fastapi.routing import APIRoute
from litellm.proxy import proxy_server
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.config_resolvers.settings_rules import JsonValue
from litellm.proxy.config_resolvers.settings_store import SettingsStore
from litellm.proxy.ui_crud_endpoints import proxy_setting_endpoints
from pydantic import JsonValue as Json, TypeAdapter, ValidationError

ALLOWED_IP_PATHS = frozenset(("/get/allowed_ips", "/add/allowed_ip", "/delete/allowed_ip"))
JSON: Final[TypeAdapter[Json]] = TypeAdapter(Json)


class Input(TypedDict):
    operation: str
    body: str
    general_settings: dict[str, JsonValue]
    database_row: dict[str, JsonValue] | None
    config: dict[str, JsonValue]
    database_connected: bool
    store_model_in_db: bool
    user_id: str


class AuditRecord(TypedDict):
    action: str
    before: object
    after: object


class RouteView(TypedDict):
    path: str
    method: str
    tags: list[str]
    documented: bool
    authenticated: bool


class Answer(TypedDict):
    status: int
    body: object
    runtime: object
    saved: object
    audit: list[AuditRecord]
    routes: list[RouteView]


class FakePrisma:
    pass


class FakeProxyConfig:
    def __init__(self, config: dict[str, JsonValue]) -> None:
        self.config = config
        self.saved: dict[str, JsonValue] | None = None

    async def get_config(self) -> dict[str, JsonValue]:
        return copy.deepcopy(self.config)

    async def save_config(self, new_config: dict[str, JsonValue]) -> None:
        self.saved = new_config


class AuditRecorder:
    def __init__(self) -> None:
        self.records: list[AuditRecord] = []

    async def create_config_audit_log(
        self,
        param_name: str,
        action: str,
        before_value: object,
        after_value: object,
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


def empty_answer(status: int, body: object) -> Answer:
    return {
        "status": status,
        "body": body,
        "runtime": None,
        "saved": None,
        "audit": [],
        "routes": [],
    }


def decode_answer(body: str) -> Answer:
    try:
        model = proxy_setting_endpoints.IPAddress.model_validate_json(body.encode())
    except ValidationError:
        return empty_answer(422, {"detail": []})
    return empty_answer(200, {"ip": model.ip})


def routes_answer() -> Answer:
    views: list[RouteView] = []
    # FastAPI keeps included routers in app.routes as lazy entries, so the module's own router is the route table
    for route in proxy_setting_endpoints.router.routes:
        if not isinstance(route, APIRoute):
            continue
        if route.path not in ALLOWED_IP_PATHS:
            continue
        methods = sorted(route.methods or ())
        if len(methods) != 1:
            continue
        views.append(
            {
                "path": route.path,
                "method": methods[0],
                "tags": [str(tag) for tag in route.tags],
                "documented": route.include_in_schema,
                "authenticated": len(route.dependant.dependencies) > 0,
            }
        )
    return {
        "status": 200,
        "body": None,
        "runtime": None,
        "saved": None,
        "audit": [],
        "routes": views,
    }


async def invoke_endpoint(input_value: Input) -> tuple[int, object]:
    user = UserAPIKeyAuth(user_id=input_value["user_id"])
    try:
        if input_value["operation"] == "get":
            result: object = JSON.validate_python(await proxy_setting_endpoints.get_allowed_ips())
        else:
            model = proxy_setting_endpoints.IPAddress.model_validate_json(input_value["body"].encode())
            if input_value["operation"] == "add":
                result = JSON.validate_python(await proxy_setting_endpoints.add_allowed_ip(model, user))
            else:
                result = JSON.validate_python(await proxy_setting_endpoints.delete_allowed_ip(model, user))
    except HTTPException as error:
        # LiteLLM answers through FastAPI's http_exception_handler, which wraps the detail
        return error.status_code, {"detail": JSON.validate_python(error.detail)}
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
    with (
        patch.object(proxy_server, "general_settings", store),
        patch.object(proxy_server, "proxy_config", proxy_config),
        patch.object(
            proxy_server,
            "prisma_client",
            FakePrisma() if input_value["database_connected"] else None,
        ),
        patch.object(proxy_server, "store_model_in_db", input_value["store_model_in_db"]),
        patch.object(proxy_server, "create_config_audit_log", recorder.create_config_audit_log),
    ):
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
        return decode_answer(input_value["body"])
    if input_value["operation"] == "routes":
        return routes_answer()
    return observe(input_value)
