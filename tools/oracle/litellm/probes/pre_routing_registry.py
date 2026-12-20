# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false
import asyncio
from typing import Protocol
from unittest.mock import patch

from litellm.router import Router
from litellm.router_strategy.quality_router.quality_router import QualityRouter
from litellm.types.router import PreRoutingHookResponse as Response
from pydantic import JsonValue
from typing_extensions import override

from probes.protocol import Operation, Strict


class Call(Strict):
    model: str
    kwargs: dict[str, JsonValue]
    tier: dict[str, JsonValue] | None = None
    deployment: dict[str, JsonValue] | None = None
    delete: str | None = None


class Output(Strict):
    attempts: list[dict[str, object]]


class Hook(Protocol):
    async def async_pre_routing_hook(self, model: str, kwargs: dict[str, object], /) -> Response | None: ...


class ProbeRouter(Router):
    async def observe(self, hook: Hook, call: Call, keys: list[str]) -> dict[str, object]:
        if call.delete is not None:
            _ = self.delete_deployment(call.delete)
        kwargs: dict[str, object] = dict(call.kwargs)
        tier = Response(model="tier", messages=None, litellm_params=call.tier)
        with patch.object(QualityRouter, "async_pre_routing_hook", return_value=tier):
            result = await hook.async_pre_routing_hook(call.model, kwargs)
        for key in self._forwarded_alias_marker_keys_the_deployment_sets(
            {"litellm_params": call.deployment}, kwargs.get("_alias_marker_forwarded_params")
        ):
            _ = kwargs.pop(key)
        return {"model": result.model if result else None, **{key: kwargs[key] for key in keys if key in kwargs}}


class PreRoutingRegistry(Operation):
    model_list: list[dict[str, JsonValue]]
    calls: list[Call]
    keys: list[str]

    @override
    def run(self) -> Output:
        router = ProbeRouter(model_list=self.model_list)
        return Output(attempts=[asyncio.run(router.observe(router, call, self.keys)) for call in self.calls])
