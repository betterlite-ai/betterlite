import asyncio
import contextlib
import io
import json
import sys
from datetime import datetime
from types import ModuleType
from typing import Final, NamedTuple, NotRequired, Protocol, TypedDict, cast

import litellm
import polars as pl
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.common_utils.encrypt_decrypt_utils import encrypt_value_helper
from litellm.proxy.spend_tracking import cloudzero_endpoints
from litellm.types.proxy.cloudzero_endpoints import (
    CloudZeroExportRequest,
    CloudZeroInitRequest,
    CloudZeroSettingsUpdate,
)
from pydantic import BaseModel, Field, JsonValue, TypeAdapter, ValidationError
from starlette.exceptions import HTTPException

litellm.suppress_debug_info = True

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
DATABASE_MODULE: Final = "litellm.integrations.cloudzero.database"
PARAM_NAME: Final = "cloudzero_settings"
MASTER_KEY: Final = "sk-b3076-master"
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class StoredSettings(TypedDict):
    api_key: str | None
    connection_id: str | None
    timezone: str | None


class Scenario(TypedDict):
    route: str
    role: str
    connected: bool
    settings: NotRequired[StoredSettings]
    body: NotRequired[JsonValue]
    body_text: NotRequired[str]


class Input(TypedDict):
    scenarios: list[Scenario]


class CallerEndpoint(Protocol):
    async def __call__(self, *, user_api_key_dict: UserAPIKeyAuth) -> BaseModel: ...


class RequestEndpoint(Protocol):
    async def __call__(
        self, *, request: BaseModel, user_api_key_dict: UserAPIKeyAuth
    ) -> BaseModel: ...


GET_SETTINGS: Final = cast(CallerEndpoint, cloudzero_endpoints.get_cloudzero_settings)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/spend_tracking/cloudzero_endpoints.py#L139
UPDATE_SETTINGS: Final = cast(RequestEndpoint, cloudzero_endpoints.update_cloudzero_settings)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/spend_tracking/cloudzero_endpoints.py#L198
INIT_SETTINGS: Final = cast(RequestEndpoint, cloudzero_endpoints.init_cloudzero_settings)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/spend_tracking/cloudzero_endpoints.py#L351
DRY_RUN: Final = cast(RequestEndpoint, cloudzero_endpoints.cloudzero_dry_run_export)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/spend_tracking/cloudzero_endpoints.py#L401
EXPORT: Final = cast(RequestEndpoint, cloudzero_endpoints.cloudzero_export)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/spend_tracking/cloudzero_endpoints.py#L459
DELETE_SETTINGS: Final = cast(CallerEndpoint, cloudzero_endpoints.delete_cloudzero_settings)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/spend_tracking/cloudzero_endpoints.py#L524


class BodyRoute(NamedTuple):
    model: type[BaseModel]
    endpoint: RequestEndpoint


BODY_ROUTES: Final[dict[str, BodyRoute]] = {
    "update_settings": BodyRoute(CloudZeroSettingsUpdate, UPDATE_SETTINGS),
    "init_settings": BodyRoute(CloudZeroInitRequest, INIT_SETTINGS),
    "dry_run": BodyRoute(CloudZeroExportRequest, DRY_RUN),
    "export": BodyRoute(CloudZeroExportRequest, EXPORT),
}

PLAIN_ROUTES: Final[dict[str, CallerEndpoint]] = {
    "get_settings": GET_SETTINGS,
    "delete_settings": DELETE_SETTINGS,
}


class ConfigRow:
    def __init__(self, param_name: str, param_value: str) -> None:
        self.param_name = param_name
        self.param_value = param_value


class ConfigTable:
    def __init__(self) -> None:
        self.row: ConfigRow | None = None

    async def find_first(self, *, where: dict[str, str]) -> ConfigRow | None:
        row = self.row
        if row is not None and row.param_name == where["param_name"]:
            return row
        return None

    async def upsert(
        self, *, where: dict[str, str], data: dict[str, dict[str, str]]
    ) -> ConfigRow:
        if self.row is None:
            self.row = ConfigRow(data["create"]["param_name"], data["create"]["param_value"])
            return self.row
        self.row = ConfigRow(where["param_name"], data["update"]["param_value"])
        return self.row

    async def delete(self, *, where: dict[str, str]) -> ConfigRow | None:
        row = self.row
        if row is not None and row.param_name == where["param_name"]:
            self.row = None
            return row
        return None


class PrismaDatabase:
    def __init__(self) -> None:
        self.litellm_config = ConfigTable()


class PrismaClient:
    def __init__(self) -> None:
        self.db = PrismaDatabase()


class ProxyServer(ModuleType):
    prisma_client: PrismaClient | None
    master_key: str
    general_settings: dict[str, JsonValue]


class FakeUsageDatabase:
    async def get_usage_data(
        self,
        limit: int | None = None,
        start_time_utc: datetime | None = None,
        end_time_utc: datetime | None = None,
    ) -> pl.DataFrame:
        del limit, start_time_utc, end_time_utc
        return pl.DataFrame()


class UsageDatabaseModule(ModuleType):
    LiteLLMDatabase: type[FakeUsageDatabase]


def install_proxy(prisma_client: PrismaClient | None) -> None:
    proxy = ProxyServer(PROXY_MODULE)
    proxy.prisma_client = prisma_client
    proxy.master_key = MASTER_KEY
    proxy.general_settings = {}
    sys.modules[PROXY_MODULE] = proxy


def install_database() -> None:
    module = UsageDatabaseModule(DATABASE_MODULE)
    module.LiteLLMDatabase = FakeUsageDatabase
    sys.modules[DATABASE_MODULE] = module


def stored_value(settings: StoredSettings) -> str:
    fields: dict[str, str] = {}
    if settings["api_key"] is not None:
        fields["api_key"] = cast(str, encrypt_value_helper(settings["api_key"]))  # pyright: ignore[reportUnnecessaryCast]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/encrypt_decrypt_utils.py#L126
    if settings["connection_id"] is not None:
        fields["connection_id"] = settings["connection_id"]
    if settings["timezone"] is not None:
        fields["timezone"] = settings["timezone"]
    return json.dumps(fields)


def caller_for(role: str) -> UserAPIKeyAuth:
    if role == "proxy_admin":
        return UserAPIKeyAuth(user_role=LitellmUserRoles.PROXY_ADMIN)
    if role == "admin_view":
        return UserAPIKeyAuth(user_role=LitellmUserRoles.PROXY_ADMIN_VIEW_ONLY)
    if role == "internal_user":
        return UserAPIKeyAuth(user_role=LitellmUserRoles.INTERNAL_USER)
    raise ValueError(f"unknown role: {role}")


def error_body(error: HTTPException) -> JsonValue:
    detail: JsonValue = JSON.validate_python(error.detail)
    return {"detail": detail}


class Issue(BaseModel):
    issue_type: str = Field(alias="type")
    loc: list[str]
    msg: str


ISSUES: Final[TypeAdapter[list[Issue]]] = TypeAdapter(list[Issue])


def validation_body(error: ValidationError) -> JsonValue:
    text = error.json(include_url=False, include_context=False, include_input=False)
    issues: list[JsonValue] = [
        {"type": issue.issue_type, "loc": ["body", *issue.loc], "msg": issue.msg}
        for issue in ISSUES.validate_json(text)
    ]
    return {"detail": issues}


def body_text_of(scenario: Scenario) -> str:
    if "body_text" in scenario:
        return scenario["body_text"]
    if "body" in scenario:
        return json.dumps(scenario["body"])
    return "{}"


async def plain_answer(endpoint: CallerEndpoint, caller: UserAPIKeyAuth) -> JsonValue:
    try:
        answer = await endpoint(user_api_key_dict=caller)
    except HTTPException as error:
        return {"status": error.status_code, "body": error_body(error)}
    return {"status": 200, "body": JSON.validate_json(answer.model_dump_json())}


async def body_answer(route: BodyRoute, text: str, caller: UserAPIKeyAuth) -> JsonValue:
    try:
        request = route.model.model_validate_json(text)
    except ValidationError as error:
        return {"status": 422, "body": validation_body(error)}
    try:
        answer = await route.endpoint(request=request, user_api_key_dict=caller)
    except HTTPException as error:
        return {"status": error.status_code, "body": error_body(error)}
    return {"status": 200, "body": JSON.validate_json(answer.model_dump_json())}


async def answer_scenario(scenario: Scenario) -> JsonValue:
    prisma: PrismaClient | None = None
    if scenario["connected"]:
        prisma = PrismaClient()
    install_proxy(prisma)
    install_database()
    if prisma is not None and "settings" in scenario:
        prisma.db.litellm_config.row = ConfigRow(
            PARAM_NAME, stored_value(scenario["settings"])
        )
    caller = caller_for(scenario["role"])
    route = scenario["route"]
    if route in PLAIN_ROUTES:
        return await plain_answer(PLAIN_ROUTES[route], caller)
    return await body_answer(BODY_ROUTES[route], body_text_of(scenario), caller)


def run(input_value: Input) -> JsonValue:
    with contextlib.redirect_stdout(io.StringIO()):
        scenarios = input_value["scenarios"]
        calls = [asyncio.run(answer_scenario(scenario)) for scenario in scenarios]
        return {"calls": calls}
