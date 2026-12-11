import sys
from types import ModuleType
from unittest.mock import patch

import httpx
from fastapi import FastAPI
from litellm.proxy.management_endpoints import prompt_cache_prediction, prompt_caching_requests
from litellm.proxy.management_endpoints.prompt_cache_prediction import UserAPIKeyAuth
from litellm.router import Router
from litellm.types.router import Deployment
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict

from b1657.fixtures.world import AuthAnswer, AuthCheck, Overrides


class Input(TypedDict):
    mode: str
    method: str
    path: str
    headers: dict[str, str]
    body: str | None


class Logging:
    def __init__(self) -> None:
        self.hook_reads: list[str] = []

    def get_proxy_hook(self, name: str) -> None:
        self.hook_reads.append(name)
        return None


class Proxy(ModuleType):
    def __init__(self, value: Input) -> None:
        super().__init__("litellm.proxy.proxy_server")
        router = Router()
        for identifier in ("current", "candidate"):
            deployment = Deployment.model_validate({
                "model_name": identifier,
                "litellm_params": {
                    "model": "anthropic/claude-test",
                    "api_key": "sk-ant-api03-fixture",
                },
                "model_info": {"id": identifier},
            })
            router.add_deployment(deployment)
        self.llm_router = None if value["mode"] == "no_router" else router
        self.prisma_client = None
        self.user_api_key_cache = None
        self.proxy_logging_obj = Logging()


class App(FastAPI):
    dependency_overrides: dict[AuthCheck, AuthAnswer]

    def __init__(self) -> None:
        super().__init__()
        self.dependency_overrides = Overrides(self.auth)
        self.include_router(prompt_cache_prediction.router)
        self.include_router(prompt_caching_requests.router)

    def auth(self) -> UserAPIKeyAuth:
        return UserAPIKeyAuth.model_validate({"api_key": "hash", "user_role": "proxy_admin"})


class Answer(TypedDict):
    status: int
    body: JsonValue


async def observe(value: Input) -> Answer:
    proxy = Proxy(value)
    transport = httpx.ASGITransport(app=App(), raise_app_exceptions=False)
    headers = {"content-type": "application/json", **value["headers"]}
    with patch.dict(sys.modules, {"litellm.proxy.proxy_server": proxy}):
        async with httpx.AsyncClient(transport=transport, base_url="http://oracle") as client:
            response = await client.request(
                value["method"], value["path"], content=value["body"], headers=headers,
            )
    return {
        "status": response.status_code,
        "body": TypeAdapter(JsonValue).validate_json(response.content)
        if response.status_code < httpx.codes.BAD_REQUEST else None,
    }
