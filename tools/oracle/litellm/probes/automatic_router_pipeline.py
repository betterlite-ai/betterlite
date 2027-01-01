import asyncio
import json
import logging
import sys
from functools import partial
from types import ModuleType
from typing import Final, TypedDict, final
from unittest.mock import patch

from litellm.proxy._types import ReconcileOutcome
from litellm.proxy.management_endpoints.model_management_endpoints import clear_cache
from litellm.router import Router
from litellm.router_utils import add_retry_fallback_headers as headers
from litellm.types.router import PreRoutingStrategy
from pydantic import BaseModel, JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

from probes.llm_classifier import Reply, ScriptedProvider
from probes.protocol import Clock, Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false, reportUnusedFunction=false


class Turn(Strict):
    model: str
    request_kwargs: dict[str, JsonValue]
    messages: list[dict[str, JsonValue]] | None
    input: str | list[JsonValue] | None


class Rejection(BaseModel):
    code: str | None = None


class Routed(TypedDict):
    routing_decision: dict[str, JsonValue] | None
    model: str
    messages: list[dict[str, JsonValue]] | None


class Output(Strict):
    model: str | None
    messages_kept: bool | None
    decision: dict[str, JsonValue] | None
    attributions: int
    status: int
    reload_completed: bool
    code: str | None = None
    headers: dict[str, str]
    request_kwargs: dict[str, JsonValue]


class AutomaticRouterPipeline(Operation):
    model_list: list[dict[str, JsonValue]]
    turn: Turn
    reload_delay_ms: int

    @override
    def run(self) -> Output:
        router = Router(model_list=self.model_list)
        provider = ScriptedProvider([Reply(tier="SIMPLE")])
        with patch.object(router, "acompletion", partial(provider.answer, "acompletion")):
            completed = asyncio.run(reload_completed(router, self.reload_delay_ms))
            return self.route(router, completed=completed)

    def route(self, hook: PreRoutingStrategy, *, completed: bool) -> Output:
        turn = self.turn
        kwargs = turn.request_kwargs.copy()
        status = 200
        code = None
        try:
            response = asyncio.run(hook.async_pre_routing_hook(turn.model, kwargs, turn.messages, turn.input))
        except HTTPException as error:
            status = error.status_code
            code = Rejection.model_validate(error, from_attributes=True).code
            response = None
        routed = TypeAdapter(Routed).validate_json(response.model_dump_json()) if response is not None else None
        additional = headers.ensure_response_additional_headers({})
        headers.apply_quality_router_decision_headers(additional, kwargs)
        additional.update(headers.complexity_router_decision_headers(kwargs))
        return Output(
            model=routed["model"] if routed else None,
            messages_kept=routed["messages"] == turn.messages if routed else None,
            status=status,
            code=code,
            decision=routed["routing_decision"] if routed else None,
            attributions=int(routed is not None and routed["routing_decision"] is not None),
            reload_completed=completed,
            headers=TypeAdapter(dict[str, str]).validate_python(additional),
            request_kwargs=TypeAdapter(dict[str, JsonValue]).validate_json(json.dumps(kwargs)),
        )


PROXY: Final = "litellm.proxy.proxy_server"


@final
class DelayedSync(ModuleType):
    def __init__(self, router: Router) -> None:
        super().__init__(PROXY)
        self.release = asyncio.Event()
        self.MODEL_RECONCILE_LOCK = asyncio.Lock()
        self.llm_router = router
        self.proxy_config = self
        self.verbose_proxy_logger = logging.getLogger("LiteLLM")
        self.prisma_client = self.verbose_proxy_logger
        self.proxy_logging_obj = self.verbose_proxy_logger

    async def _add_deployment_locked(
        self, *, prisma_client: logging.Logger, proxy_logging_obj: logging.Logger
    ) -> ReconcileOutcome:
        del prisma_client, proxy_logging_obj
        _ = await self.release.wait()
        return ReconcileOutcome(still_desired=None, live_after=frozenset())


async def reload_completed(router: Router, delay_ms: int) -> bool:
    proxy = DelayedSync(router)
    loop = asyncio.get_running_loop()
    advanced = Clock(unix_millis=0, monotonic_millis=round(loop.time() * 1000) + delay_ms)
    with patch.dict(sys.modules, {PROXY: proxy}):
        pending = asyncio.create_task(clear_cache())
        await asyncio.sleep(0)
        with patch.object(loop, "time", advanced.monotonic):
            # Run expired timers and their wakeups before letting the reconcile finish.
            await asyncio.sleep(0)
            await asyncio.sleep(0)
            proxy.release.set()
            result = await pending
            return result.live_after is not None
