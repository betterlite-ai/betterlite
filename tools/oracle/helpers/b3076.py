import asyncio
import contextlib
import io
import json
import sys
from datetime import datetime
from types import ModuleType
from typing import Final, NotRequired, TypedDict

import litellm
import polars as pl
from fastapi import HTTPException
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.common_utils.encrypt_decrypt_utils import encrypt_value_helper
from litellm.proxy.spend_tracking import cloudzero_endpoints
from litellm.types.proxy.cloudzero_endpoints import (
    CloudZeroExportRequest,
    CloudZeroInitRequest,
    CloudZeroSettingsUpdate,
)
from pydantic import JsonValue, TypeAdapter, ValidationError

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
        create = data["create"]
        update = data["update"]
        if self.row is None:
            self.row = ConfigRow(create["param_name"], create["param_value"])
            return self.row
        self.row = ConfigRow(where["param_name"], update["param_value"])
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
    api_key = settings["api_key"]
    connection_id = settings["connection_id"]
    timezone = settings["timezone"]
    if api_key is not None:
        fields["api_key"] = encrypt_value_helper(api_key)
    if connection_id is not None:
        fields["connection_id"] = connection_id
    if timezone is not None:
        fields["timezone"] = timezone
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


def validation_body(error: ValidationError) -> JsonValue:
    issues: list[JsonValue] = []
    for issue in error.errors(include_url=False):
        loc: list[JsonValue] = ["body"]
        for part in issue["loc"]:
            loc.append(part)
        entry: dict[str, JsonValue] = {
            "type": issue["type"],
            "loc": loc,
            "msg": issue["msg"],
        }
        issues.append(entry)
    return {"detail": issues}


def body_text_of(scenario: Scenario) -> str:
    if "body_text" in scenario:
        return scenario["body_text"]
    if "body" in scenario:
        return json.dumps(scenario["body"])
    return "{}"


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
    route = scenario["route"]
    caller = caller_for(scenario["role"])
    if route == "get_settings":
        try:
            view = await cloudzero_endpoints.get_cloudzero_settings(
                user_api_key_dict=caller
            )
        except HTTPException as error:
            return {"status": error.status_code, "body": error_body(error)}
        return {"status": 200, "body": JSON.validate_json(view.model_dump_json())}
    if route == "delete_settings":
        try:
            deleted = await cloudzero_endpoints.delete_cloudzero_settings(
                user_api_key_dict=caller
            )
        except HTTPException as error:
            return {"status": error.status_code, "body": error_body(error)}
        return {"status": 200, "body": JSON.validate_json(deleted.model_dump_json())}
    text = body_text_of(scenario)
    if route == "update_settings":
        try:
            update = CloudZeroSettingsUpdate.model_validate_json(text)
        except ValidationError as error:
            return {"status": 422, "body": validation_body(error)}
        try:
            updated = await cloudzero_endpoints.update_cloudzero_settings(
                request=update, user_api_key_dict=caller
            )
        except HTTPException as error:
            return {"status": error.status_code, "body": error_body(error)}
        return {"status": 200, "body": JSON.validate_json(updated.model_dump_json())}
    if route == "init_settings":
        try:
            init = CloudZeroInitRequest.model_validate_json(text)
        except ValidationError as error:
            return {"status": 422, "body": validation_body(error)}
        try:
            initialized = await cloudzero_endpoints.init_cloudzero_settings(
                request=init, user_api_key_dict=caller
            )
        except HTTPException as error:
            return {"status": error.status_code, "body": error_body(error)}
        return {"status": 200, "body": JSON.validate_json(initialized.model_dump_json())}
    if route == "dry_run":
        try:
            dry_run = CloudZeroExportRequest.model_validate_json(text)
        except ValidationError as error:
            return {"status": 422, "body": validation_body(error)}
        try:
            preview = await cloudzero_endpoints.cloudzero_dry_run_export(
                request=dry_run, user_api_key_dict=caller
            )
        except HTTPException as error:
            return {"status": error.status_code, "body": error_body(error)}
        return {"status": 200, "body": JSON.validate_json(preview.model_dump_json())}
    if route == "export":
        try:
            export = CloudZeroExportRequest.model_validate_json(text)
        except ValidationError as error:
            return {"status": 422, "body": validation_body(error)}
        try:
            exported = await cloudzero_endpoints.cloudzero_export(
                request=export, user_api_key_dict=caller
            )
        except HTTPException as error:
            return {"status": error.status_code, "body": error_body(error)}
        return {"status": 200, "body": JSON.validate_json(exported.model_dump_json())}
    raise ValueError(f"unknown route: {route}")


def answer(scenario: Scenario) -> JsonValue:
    with contextlib.redirect_stdout(io.StringIO()):
        return asyncio.run(answer_scenario(scenario))


def run(input_value: Input) -> JsonValue:
    calls: list[JsonValue] = []
    for scenario in input_value["scenarios"]:
        calls.append(answer(scenario))
    return {"calls": calls}
