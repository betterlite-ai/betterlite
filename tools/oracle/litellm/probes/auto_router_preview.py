import sys
from types import SimpleNamespace
from typing import NotRequired
from unittest.mock import patch

from fastapi import FastAPI
from fastapi.testclient import TestClient
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.user_api_key_auth import user_api_key_auth
from litellm.proxy.management_endpoints.auto_router_endpoints import router
from litellm.router import Router
from litellm.types.management_endpoints import auto_router_endpoints as wire
from pydantic import JsonValue, TypeAdapter, ValidationError
from typing_extensions import TypedDict, override

from probes.protocol import MAX_MESSAGE_BYTES, Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false


class WireBody(TypedDict):
    messages: list[dict[str, JsonValue]]
    system: NotRequired[str | list[dict[str, JsonValue]]]
    tools: NotRequired[list[dict[str, JsonValue]]]


class Output(Strict):
    status: int
    body: WireBody | None
    preview_status: int | None


def admin() -> UserAPIKeyAuth:
    return UserAPIKeyAuth(user_role=LitellmUserRoles.PROXY_ADMIN)


def preview_status(body: str) -> int:
    app = FastAPI()
    app.include_router(router)
    app.dependency_overrides[user_api_key_auth] = admin
    proxy = SimpleNamespace(
        llm_router=Router(), premium_user=True, prisma_client=None, proxy_logging_obj=None,
        general_settings={}, user_model=None, user_api_key_cache=None,
    )
    with (
        patch.dict(sys.modules, {"litellm.proxy.proxy_server": proxy}),
        TestClient(app, raise_server_exceptions=False) as client,
    ):
        headers = {"content-type": "application/json"}
        return client.post("/auto_router/test_routing", content=body, headers=headers).status_code


class AutoRouterPreview(Operation):
    body: str
    pad: bool = False
    preview: str | None = None

    @override
    def run(self) -> Strict:
        body = self.body.ljust(MAX_MESSAGE_BYTES + 1) if self.pad else self.body
        status = None if self.preview is None else preview_status(self.preview)
        try:
            request = wire.AutoRouterRoutingTestRequest.model_validate_json(body)
        except ValidationError:
            return Output(status=422, body=None, preview_status=status)
        wire_body = TypeAdapter(WireBody).validate_python(request.wire_body())
        return Output(status=200, body=wire_body, preview_status=status)
