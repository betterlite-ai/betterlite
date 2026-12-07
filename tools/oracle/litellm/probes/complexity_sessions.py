import asyncio
from typing import Final, Protocol, TypedDict
from unittest.mock import patch

from litellm.router import Router
from litellm.router_strategy.complexity_router import complexity_router
from litellm.router_strategy.complexity_router.complexity_router import ComplexityRouter
from litellm.types.router import PreRoutingHookResponse, RoutingContext
from litellm.types.utils import StandardLoggingRoutingDecision
from pydantic import Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import InjectedRandom, Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true
# pyright: reportMissingTypeStubs=false, reportUnknownMemberType=false, reportUnusedCallResult=false

MODEL_NAME: Final = "probe"

class MessageInput(TypedDict):
    role: str
    content: str

class ClassifiedInput(Strict):
    model: str
    decision: dict[str, JsonValue] = Field(default_factory=dict)

class StepInput(Strict):
    messages: list[MessageInput] = Field(default_factory=list)
    request_kwargs: dict[str, JsonValue] = Field(default_factory=dict)
    classified: ClassifiedInput | None = None
    cancel_writes: bool = False

class StepOutput(Strict):
    model: str | None
    decision: dict[str, JsonValue] | None
    session_affinity_ttl_seconds: int | None
    litellm_params: dict[str, JsonValue] | None
    writes: list[dict[str, JsonValue]]
    error: str | None

class Output(Strict):
    steps: list[StepOutput]
    cache: list[dict[str, JsonValue]]
    classifier_calls: int

class ResponseFields(TypedDict):
    routing_decision: dict[str, JsonValue] | None
    litellm_params: dict[str, JsonValue] | None

_RESPONSE: Final = TypeAdapter(ResponseFields)
_DECISION: Final = TypeAdapter(StandardLoggingRoutingDecision)

# the hook as the router calls it: the concrete method's bare dict and list are partially unknown
class PreRoutingHook(Protocol):
    async def async_pre_routing_hook(
        self, model: str, request_kwargs: dict[str, JsonValue], messages: list[dict[str, JsonValue]] | None
    ) -> PreRoutingHookResponse | None: ...

# random.choice does not route through random(), so the pick consumes the injected sample itself
class InjectedChoice:
    def __init__(self, generator: InjectedRandom) -> None:
        self.generator: InjectedRandom = generator

    def choice(self, seq: list[str]) -> str:
        picked = int(self.generator.random() * len(seq))
        return seq[picked]

class ProbePlugin:
    async def run(self, context: RoutingContext) -> RoutingContext:
        return context

class SessionCache:
    def __init__(self, pins: dict[str, JsonValue], expired: list[str]) -> None:
        self.entries: dict[str, JsonValue] = dict(pins)
        self.expired: set[str] = set(expired)
        self.writes: list[dict[str, JsonValue]] = []
        self.cancelled: bool = False

    async def get(self, key: str) -> JsonValue | None:
        if key in self.expired:
            return None
        return self.entries.get(key)

    async def set(self, key: str, value: JsonValue, ttl: int) -> None:
        if self.cancelled:
            raise asyncio.CancelledError
        self.entries[key] = value
        self.expired.discard(key)
        self.writes.append({"key": key, "value": value, "ttl": ttl})

    def take_writes(self) -> list[dict[str, JsonValue]]:
        taken = self.writes
        self.writes = []
        return taken

    def snapshot(self) -> list[dict[str, JsonValue]]:
        return [{"key": key, "value": self.entries[key]} for key in sorted(self.entries)]

# async_pre_routing_hook's collaborators, answered per step from the case
class Stubs:
    def __init__(self) -> None:
        self.messages: list[MessageInput] | None = None
        self.response: PreRoutingHookResponse | None = None
        self.calls: int = 0

    def resolve(
        self, messages: list[dict[str, JsonValue]] | None, request_kwargs: dict[str, JsonValue]
    ) -> list[MessageInput] | None:
        _ = (messages, request_kwargs)
        return self.messages

    async def identity(
        self, response: PreRoutingHookResponse | None, *args: object, **kwargs: object
    ) -> PreRoutingHookResponse | None:
        _ = (args, kwargs)
        return response

    async def classify(self, **kwargs: object) -> PreRoutingHookResponse | None:
        _ = kwargs
        self.calls += 1
        return self.response

    async def placement(self, *args: object, **kwargs: object) -> None:
        _ = (args, kwargs)

class ComplexitySessions(Operation):
    classification_mode: str | None = None
    session_affinity: bool | None = None
    plugins: bool = False
    plan_mode_min_tier: str | None = None
    tiers: dict[str, str | list[str]] = Field(default_factory=dict)
    pins: dict[str, JsonValue] = Field(default_factory=dict)
    expired_pins: list[str] = Field(default_factory=list)
    steps: list[StepInput] = Field(default_factory=list)

    @override
    def run_with(self, generator: InjectedRandom) -> Output:
        return asyncio.run(self._run(generator))

    async def _run(self, generator: InjectedRandom) -> Output:
        world = World(self)
        with patch.object(complexity_router, "random", InjectedChoice(generator)):
            steps = [await world.step(step) for step in self.steps]
        return Output(steps=steps, cache=world.cache.snapshot(), classifier_calls=world.stubs.calls)

    def configured(self) -> dict[str, object]:
        mode = self.classification_mode
        return {
            "tiers": dict(self.tiers), "classification_mode": "every_request" if mode is None else mode,
            "session_affinity": self.session_affinity is True, "deployment_affinity": True,
            "session_affinity_ttl_seconds": 3600, "plan_mode_min_tier": self.plan_mode_min_tier,
            "plugins": [ProbePlugin()] if self.plugins else None,
        }

class World:
    def __init__(self, operation: ComplexitySessions) -> None:
        self.cache: SessionCache = SessionCache(operation.pins, operation.expired_pins)
        self.router: Router = Router()
        object.__setattr__(self.router.cache, "async_get_cache", self.cache.get)
        object.__setattr__(self.router.cache, "async_set_cache", self.cache.set)
        self.complexity: ComplexityRouter = ComplexityRouter(
            model_name=MODEL_NAME, litellm_router_instance=self.router,
            complexity_router_config=operation.configured(), derive_savings_baseline=False,
        )
        self.stubs: Stubs = Stubs()
        object.__setattr__(self.complexity, "_resolve_messages", self.stubs.resolve)
        object.__setattr__(self.complexity, "_request_context_fit", self.stubs.identity)
        object.__setattr__(self.complexity, "_classify_and_route", self.stubs.classify)
        object.__setattr__(self.complexity, "_apply_prompt_cache_routing", self.stubs.identity)
        object.__setattr__(self.complexity, "_gate_response_modality", self.stubs.identity)
        object.__setattr__(self.complexity, "_gate_response_health", self.stubs.identity)
        object.__setattr__(self.complexity, "_context_window_placement", self.stubs.placement)

    async def step(self, step: StepInput) -> StepOutput:
        self.cache.cancelled = step.cancel_writes
        self.stubs.messages = step.messages
        classified = step.classified
        self.stubs.response = (
            None
            if classified is None
            else PreRoutingHookResponse(
                model=classified.model,
                messages=None,
                routing_decision=_DECISION.validate_python(dict(classified.decision)),
            )
        )
        hook: PreRoutingHook = self.complexity
        try:
            response = await hook.async_pre_routing_hook(
                model=MODEL_NAME, request_kwargs=dict(step.request_kwargs), messages=None
            )
        except asyncio.CancelledError:
            return _step_output(None, self.cache.take_writes(), "write_cancelled")
        return _step_output(response, self.cache.take_writes(), None)

def _step_output(
    response: PreRoutingHookResponse | None, writes: list[dict[str, JsonValue]], error: str | None
) -> StepOutput:
    if response is None:
        return StepOutput(model=None, decision=None, session_affinity_ttl_seconds=None,
                          litellm_params=None, writes=writes, error=error)
    fields = _RESPONSE.validate_json(response.model_dump_json())
    return StepOutput(model=response.model, decision=fields["routing_decision"],
                      session_affinity_ttl_seconds=response.session_affinity_ttl_seconds,
                      litellm_params=fields["litellm_params"], writes=writes, error=error)
