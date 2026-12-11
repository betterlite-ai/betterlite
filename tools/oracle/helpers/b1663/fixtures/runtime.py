import copy
import sys
from http import HTTPStatus
from types import ModuleType
from typing import Literal, TypedDict

import httpx
import litellm
from fastapi import FastAPI
from litellm.integrations.custom_logger import CustomLogger
from litellm.integrations.websearch_interception.handler import WebSearchInterceptionLogger
from litellm.litellm_core_utils.logging_callback_manager import LoggingCallbackManager
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.ui_crud_endpoints import proxy_setting_endpoints
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

from b1657.fixtures.world import AuthAnswer, AuthCheck, Overrides


class Input(TypedDict):
    kind: Literal["Semantic", "WebSearch", "ToolSearch"]
    body: str | None
    config: dict[str, JsonValue]
    connected: bool
    active: bool
    admin: bool


class Config:
    def __init__(self, value: Input) -> None:
        self.stored = value["config"]
        self.reloads = 0
        self.saved: dict[str, JsonValue] | None = None

    async def get_config(self) -> dict[str, JsonValue]:
        self.reloads += 1
        return copy.deepcopy(self.stored)

    async def save_config(self, *, new_config: dict[str, JsonValue]) -> None:
        self.stored = new_config
        self.saved = TypeAdapter(dict[str, JsonValue]).validate_python(
            new_config["litellm_settings"]
        )


class Proxy(ModuleType):
    def __init__(self, value: Input) -> None:
        super().__init__("litellm.proxy.proxy_server")
        self.proxy_config = Config(value)
        self.prisma_client = "connected" if value["connected"] else None
        self.store_model_in_db = True

    async def create_config_audit_log(
        self,
        *,
        param_name: str,
        action: str,
        before_value: JsonValue,
        after_value: JsonValue,
        user_api_key_dict: UserAPIKeyAuth,
    ) -> None:
        del param_name, action, before_value, after_value, user_api_key_dict


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self, value: Input) -> None:
        super().__init__()
        self.role = (
            LitellmUserRoles.PROXY_ADMIN
            if value["admin"]
            else LitellmUserRoles.PROXY_ADMIN_VIEW_ONLY
        )
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(proxy_setting_endpoints.router)

    def auth(self) -> UserAPIKeyAuth:
        return UserAPIKeyAuth(user_id="actor", user_role=self.role)


class Answer(TypedDict):
    status: int
    body: JsonValue
    saved: dict[str, JsonValue] | None
    reloads: int


class Activation(LoggingCallbackManager):
    def __init__(self, *, active: bool) -> None:
        super().__init__()
        self.loggers: list[CustomLogger] = [WebSearchInterceptionLogger()] if active else []

    @override
    def get_custom_loggers_for_type(self, callback_type: type[CustomLogger]) -> list[CustomLogger]:
        del callback_type
        return self.loggers


async def observe(value: Input) -> Answer:
    proxy = Proxy(value)
    module_name = "litellm.proxy.proxy_server"
    previous = sys.modules.get(module_name)
    sys.modules[module_name] = proxy
    previous_manager = litellm.logging_callback_manager
    litellm.logging_callback_manager = Activation(active=value["active"])
    try:
        return await request(value, proxy)
    finally:
        litellm.logging_callback_manager = previous_manager
        if previous is None:
            del sys.modules[module_name]
        else:
            sys.modules[module_name] = previous


async def request(value: Input, proxy: Proxy) -> Answer:
    endpoints = {
        "Semantic": "mcp_semantic_filter_settings",
        "WebSearch": "websearch_interception_settings",
        "ToolSearch": "mcp_tool_search_settings",
    }
    body = value["body"]
    prefix = "get" if body is None else "update"
    transport = httpx.ASGITransport(app=App(value), raise_app_exceptions=False)
    async with httpx.AsyncClient(transport=transport, base_url="http://oracle") as client:
        response = await client.request(
            "GET" if body is None else "PATCH",
            f"/{prefix}/{endpoints[value['kind']]}",
            content=body,
            headers={"content-type": "application/json"},
        )
    return {
        "status": response.status_code,
        "body": TypeAdapter(JsonValue).validate_json(response.content)
        if response.status_code < HTTPStatus.BAD_REQUEST
        else None,
        "saved": proxy.proxy_config.saved,
        "reloads": proxy.proxy_config.reloads,
    }
