import asyncio
from typing import Final, Literal
from unittest.mock import patch

from litellm.router import Router
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

from probes.complexity_placement_gates import ProbeEligibility
from probes.complexity_sessions import PreRoutingHook
from probes.complexity_turn_overrides import ProbeRouter
from probes.protocol import Operation, ProbeError, Strict
from probes.routing_plugins import Classifier, ClassifierSpec, Keep, KeepSpec

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true


class Response(TypedDict):
    model: str
    messages: list[dict[str, JsonValue]] | None
    routing_decision: dict[str, JsonValue]


RESPONSE: Final = TypeAdapter(Response)
FIELDS: Final = TypeAdapter(dict[str, JsonValue])


class Output(Strict):
    model: str
    tier: JsonValue
    cause: JsonValue
    signals: JsonValue
    messages: list[dict[str, JsonValue]] | None
    probes: list[str]
    chosen: JsonValue
    adaptive: JsonValue
    status_code: int
    code: str | None


class ComplexityPipeline(Operation):
    mode: Literal["heuristic", "filtered", "adaptive"]
    messages: list[dict[str, JsonValue]]
    resolved: list[dict[str, JsonValue]] | None
    default_model: str | None
    windows: dict[str, int]
    vision: list[str]
    unhealthy: str | None

    def deployments(self, model_name: str) -> list[dict[str, JsonValue]]:
        info: dict[str, JsonValue] = {"supports_vision": model_name in self.vision}
        if model_name in self.windows:
            info["max_input_tokens"] = self.windows[model_name]
        return [{"litellm_params": {"model": model_name}, "model_info": info}]

    def config(self) -> dict[str, object]:
        tiers: dict[str, JsonValue] = {"SIMPLE": "fast", "MEDIUM": "base", "COMPLEX": "sight", "REASONING": "deep"}
        config: dict[str, object] = {
            "tiers": tiers,
            "modality_routing": True,
            "enable_context_window_escalation": True,
            "max_tokens_from_tier_model": False,
            "adaptive": self.mode == "adaptive",
            "deployment_affinity": False,
        }
        if self.mode == "filtered":
            tiers["MEDIUM"] = ["blocked", "base"]
            config.update(
                classifier_type="custom",
                classifier_plugin=Classifier(ClassifierSpec(), []),
                classifier_fallback="default_model",
                default_model=self.default_model,
                plugins=[Keep(KeepSpec(keep=["base"]), [])],
            )
        return config

    @override
    def run(self) -> Output:
        return asyncio.run(self.route())

    async def invoke(self, hook: PreRoutingHook, metadata: dict[str, JsonValue]) -> Response:
        result = await hook.async_pre_routing_hook(
            model="probe", request_kwargs={"metadata": metadata}, messages=self.messages
        )
        if result is None:
            raise ProbeError("invalid_request", "expected a routing decision")
        # Health failover can attach read-only tier parameters that Pydantic cannot serialize.
        return RESPONSE.validate_json(
            result.model_dump_json(
                include={"model": True, "messages": True, "routing_decision": {"tier", "cause", "signals"}}
            )
        )

    async def route(self) -> Output:
        router = Router()
        eligibility = ProbeEligibility({} if self.unhealthy is None else {self.unhealthy: "no_healthy"})
        hook = ProbeRouter(
            model_name="probe",
            litellm_router_instance=router,
            complexity_router_config=self.config(),
            default_model=self.default_model,
        )
        metadata: dict[str, JsonValue] = {}
        resolved = self.messages if self.resolved is None else self.resolved
        with (
            patch.object(router, "get_model_list", self.deployments),
            patch.object(router, "async_get_healthy_deployments", eligibility.can_serve),
            patch.object(hook, "_counted_request_tokens", return_value=20),
            patch.object(hook, "_resolve_messages", return_value=resolved),
        ):
            response = await self.invoke(hook, metadata)
        decision = response["routing_decision"]
        adaptive = metadata.get("adaptive_router_decision")
        return Output(
            model=response["model"],
            tier=decision.get("tier"),
            cause=decision.get("cause"),
            signals=decision.get("signals"),
            messages=response["messages"],
            probes=[call.group for call in eligibility.calls],
            chosen=metadata.get("adaptive_router_chosen_model"),
            adaptive=None if adaptive is None else FIELDS.validate_python(adaptive).get("chosen_model"),
            status_code=200,
            code=None,
        )
