import asyncio
from contextlib import nullcontext
from unittest.mock import patch

from litellm.caching.dual_cache import DualCache
from litellm.router_strategy.budget_limiter import RouterBudgetLimiting
from pydantic import JsonValue
from typing_extensions import override

from probes.deployment_affinity import Deployment
from probes.prompt_affinity import Check
from probes.protocol import Operation, Strict
from probes.routing_budget_state import budget, make_store

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false


class BudgetDeployment(Deployment):
    use_litellm_proxy: bool = False


class Output(Strict):
    selected: list[str] | None


class RoutingBudgets(Operation):
    deployments: list[BudgetDeployment]
    limit: int
    spends: dict[str, int] | None
    tags: list[str]
    remove: bool

    @override
    def run(self) -> Output:
        return asyncio.run(self.filtered())

    async def filtered(self) -> Output:
        store = make_store()
        if self.spends is not None:
            store.values.update(self.spends)
        cache = DualCache(redis_cache=store)
        limiter = RouterBudgetLimiting(cache, None)
        config = budget(str(self.limit), "1d")
        limiter.provider_budget_config = {"openai": config, "litellm_proxy": config}
        limiter.deployment_budget_config = {"a": config}
        limiter.tag_budget_config = {"paid": config}
        if self.remove:
            limiter.unregister_deployment_budget("a")
        unavailable = patch.object(cache, "async_batch_get_cache", return_value=None)
        with unavailable if self.spends is None else nullcontext():
            return await self.select(limiter)

    async def select(self, limiter: Check) -> Output:
        pool: list[dict[str, JsonValue]] = [
            {
                "model_name": "gpt",
                "litellm_params": {
                    "model": entry.model,
                    "use_litellm_proxy": entry.use_litellm_proxy,
                },
                "model_info": {"id": entry.id},
            }
            for entry in self.deployments
        ]
        tags: list[JsonValue] = [*self.tags]
        kwargs: dict[str, JsonValue] = {"metadata": {"tags": tags}}
        try:
            kept = await limiter.async_filter_deployments("gpt", pool, None, kwargs)
        except ValueError as error:
            if not str(error).startswith("No deployments available - crossed budget"):
                raise
            return Output(selected=None)
        pairs = zip(self.deployments, pool, strict=True)
        return Output(selected=[entry.id for entry, row in pairs if row in kept])
