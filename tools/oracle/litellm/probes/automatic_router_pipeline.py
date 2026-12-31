import asyncio
import json
from functools import partial
from typing import Protocol, TypedDict
from unittest.mock import patch

from litellm.router import Router
from litellm.router_utils import add_retry_fallback_headers as headers
from litellm.types.router import PreRoutingHookResponse
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

from probes.llm_classifier import Reply, ScriptedProvider
from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true


class Turn(Strict):
    model: str
    request_kwargs: dict[str, JsonValue]
    messages: list[dict[str, JsonValue]] | None
    input: str | list[JsonValue] | None


class Routed(TypedDict):
    model: str
    messages: list[dict[str, JsonValue]] | None


class Hook(Protocol):
    async def async_pre_routing_hook(
        self, model: str, kwargs: dict[str, object], messages: list[dict[str, JsonValue]] | None,
        value: str | list[JsonValue] | None, /,
    ) -> PreRoutingHookResponse | None: ...


class Output(Strict):
    model: str | None
    messages_kept: bool | None
    status: int
    code: str | None = None
    headers: dict[str, str]
    request_kwargs: dict[str, JsonValue]


class AutomaticRouterPipeline(Operation):
    model_list: list[dict[str, JsonValue]]
    turn: Turn

    @override
    def run(self) -> Output:
        router = Router(model_list=self.model_list)
        provider = ScriptedProvider([Reply(tier="SIMPLE")])
        with patch.object(router, "acompletion", partial(provider.answer, "acompletion")):
            return self.route(router)

    def route(self, hook: Hook) -> Output:
        turn = self.turn
        kwargs: dict[str, object] = dict(turn.request_kwargs)
        status = 200
        try:
            response = asyncio.run(hook.async_pre_routing_hook(turn.model, kwargs, turn.messages, turn.input))
        except HTTPException as error:
            status = error.status_code
            response = None
        routed = TypeAdapter(Routed).validate_json(response.model_dump_json()) if response is not None else None
        additional = headers.ensure_response_additional_headers({})
        headers.apply_quality_router_decision_headers(additional, kwargs)
        additional.update(headers.complexity_router_decision_headers(kwargs))
        return Output(
            model=routed["model"] if routed else None,
            messages_kept=routed["messages"] == turn.messages if routed else None,
            status=status,
            headers=TypeAdapter(dict[str, str]).validate_python(additional),
            request_kwargs=TypeAdapter(dict[str, JsonValue]).validate_json(json.dumps(kwargs)),
        )
