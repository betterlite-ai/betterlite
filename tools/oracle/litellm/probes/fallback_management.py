import asyncio
import sys
from collections.abc import Mapping
from types import ModuleType
from typing import Final, final
from unittest.mock import patch

from fastapi import HTTPException
from litellm.proxy.management_endpoints.fallback_management_endpoints import create_fallback, get_fallback
from litellm.types.management_endpoints.router_settings_endpoints import FallbackCreateRequest
from pydantic import Field
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

PROXY: Final = "litellm.proxy.proxy_server"


class Result(Strict):
    status: int
    live: list[str]


@final
class Proxy(ModuleType):
    store_model_in_db = True

    def __init__(self) -> None:
        super().__init__(PROXY)
        self.proxy_config = self
        self.prisma_client = self
        self.db = self
        self.litellm_config = self
        self.llm_router = self
        self.model_names = ("a", "old", "new")
        self.fallbacks = [{"a": ["old"]}]

    async def get_config(self) -> dict[str, dict[str, list[dict[str, list[str]]]]]:
        return {"router_settings": {"fallbacks": self.fallbacks.copy()}}

    @staticmethod
    async def upsert(*, where: Mapping[str, str], data: Mapping[str, Mapping[str, str]]) -> None:
        raise OSError("writer unavailable", where["param_name"], data["update"]["param_value"])


class FallbackManagement(Operation):
    body: str
    size: int = Field(ge=0, le=1048577)

    @override
    def run(self) -> Result:
        request = FallbackCreateRequest.model_validate_json(self.body.encode().ljust(self.size))
        with patch.dict(sys.modules, {PROXY: Proxy()}):
            status = 200
            try:
                _ = asyncio.run(create_fallback(request))
            except HTTPException as error:
                status = error.status_code
            current = asyncio.run(get_fallback("a"))
            return Result(status=status, live=current.fallback_models)
