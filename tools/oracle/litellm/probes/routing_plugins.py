import asyncio
from collections.abc import Sequence
from typing import ClassVar, Final, Literal, Protocol
from unittest.mock import patch

from litellm.router import Router
from litellm.router_strategy.complexity_router import complexity_router
from litellm.router_strategy.complexity_router.complexity_router import ComplexityRouter
from litellm.router_strategy.complexity_router.config import ComplexityTier
from litellm.types.router import RoutingContext
from pydantic import BaseModel, ConfigDict, Field, JsonValue, TypeAdapter
from typing_extensions import TypedDict, override

from probes.protocol import InjectedRandom, Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true
# pyright: reportMissingTypeStubs=false, reportUnknownMemberType=false, reportUnusedCallResult=false


class KeepSpec(Strict):
    keep: list[str] | None = None
    signal: str = ""
    pad: int = Field(default=0, ge=0)
    echo: bool = False


class ClassifierSpec(Strict):
    label: str | None = None
    action: Literal["answer", "hang", "fail", "cancel"] = "answer"


class Output(Strict):
    seen: list[list[str]]
    signals: dict[str, JsonValue] | None = None
    candidates: list[str] | None = None
    kept: list[str] | None = None
    tier: str | None = None
    tier_signals: list[str] = Field(default_factory=list)
    cause: str | None = None
    model: str | None = None
    error: str | None = None


# what _run_routing_plugins stamps on the request metadata
class Stamped(BaseModel):
    model_config: ClassVar[ConfigDict] = ConfigDict(extra="ignore")
    routing_plugin_signals: dict[str, JsonValue] | None = None
    candidates: list[str] | None = Field(default=None, alias="_routing_plugin_candidate_models")


class HealthyParams(TypedDict):
    model: str


class HealthyDeployment(TypedDict):
    litellm_params: HealthyParams


HEALTHY: Final = TypeAdapter(list[HealthyDeployment])


class RouterView(Protocol):
    async def async_get_healthy_deployments(
        self, model: str, request_kwargs: dict[str, object]
    ) -> list[dict[str, JsonValue]] | dict[str, JsonValue]: ...


async def _filtered_output(router: RouterView, kwargs: dict[str, object], output: Output) -> Output:
    try:
        healthy = await router.async_get_healthy_deployments("g", kwargs)
    except ValueError:
        return output.model_copy(update={"error": "no_deployments"})
    kept = [deployment["litellm_params"]["model"] for deployment in HEALTHY.validate_python(healthy)]
    return output.model_copy(update={"kept": kept})


# the case's scripted plugin: keep the listed models (all when none are listed) and count what is left
class Keep:
    def __init__(self, spec: KeepSpec, seen: list[list[str]]) -> None:
        self.spec: KeepSpec = spec
        self.seen: list[list[str]] = seen

    async def run(self, context: RoutingContext) -> RoutingContext:
        self.seen.append(list(context.candidate_models))
        if self.spec.keep is not None:
            keep = self.spec.keep
            context.candidate_models = [model for model in context.candidate_models if model in keep]
        context.signals[self.spec.signal] = len(context.candidate_models)
        context.metadata["pad"] = "x" * self.spec.pad
        if self.spec.echo:
            context.signals["raw"] = context.raw_messages
            context.signals["structured"] = context.structured_messages
        return context


class Classifier:
    def __init__(self, spec: ClassifierSpec, seen: list[list[str]]) -> None:
        self.spec: ClassifierSpec = spec
        self.seen: list[list[str]] = seen

    async def classify(self, context: RoutingContext) -> str | None:
        self.seen.append(list(context.candidate_models))
        # the snapshot is informational, so clearing it must not change the pick
        context.candidate_models.clear()
        if self.spec.action == "hang":
            raise TimeoutError("the scripted classifier plugin hung past its deadline")
        if self.spec.action == "cancel":
            raise asyncio.CancelledError
        if self.spec.action == "fail":
            raise RuntimeError("the scripted classifier plugin failed")
        return self.spec.label


# random.choice does not route through random(), so the pick consumes the injected sample itself
class InjectedChoice:
    def __init__(self, generator: InjectedRandom) -> None:
        self.generator: InjectedRandom = generator

    def choice(self, seq: Sequence[str]) -> str:
        return seq[int(self.generator.random() * len(seq))]


class RoutingPlugins(Operation):
    stage: Literal["router", "classify", "tier"] = "router"
    models: list[str] = Field(default_factory=list)
    plugins: list[KeepSpec] = Field(default_factory=list)
    tiers: dict[str, list[str]] = Field(default_factory=dict)
    classifier: ClassifierSpec = Field(default_factory=ClassifierSpec)
    default_model_fallback: bool = False
    default_model: str | None = None
    timeout_ms: int | None = Field(default=None, gt=0)
    messages: list[dict[str, JsonValue]] = Field(default_factory=list)

    @override
    def run_with(self, generator: InjectedRandom) -> Output:
        seen: list[list[str]] = []
        with patch.object(complexity_router, "random", InjectedChoice(generator)):
            if self.stage == "router":
                return asyncio.run(self._router(seen))
            return asyncio.run(self._complexity(seen))

    async def _router(self, seen: list[list[str]]) -> Output:
        model_list: list[dict[str, JsonValue]] = [
            {"model_name": "g", "litellm_params": {"model": model}, "model_info": {"id": str(index)}}
            for index, model in enumerate(self.models)
        ]
        router = Router(model_list=model_list, plugins=[Keep(spec, seen) for spec in self.plugins])
        metadata: dict[str, JsonValue] = {}
        kwargs: dict[str, object] = {"metadata": metadata}
        await router.async_pre_routing_hook(model="g", request_kwargs=kwargs, messages=self.messages)
        stamped = Stamped.model_validate(metadata)
        output = Output(seen=seen, signals=stamped.routing_plugin_signals, candidates=stamped.candidates)
        return await _filtered_output(router, kwargs, output)

    async def _complexity(self, seen: list[list[str]]) -> Output:
        deployments: list[dict[str, JsonValue]] = [
            {"model_name": model, "litellm_params": {"model": f"openai/{model}"}}
            for models in self.tiers.values()
            for model in models
        ]
        router = ComplexityRouter(
            model_name="auto",
            litellm_router_instance=Router(model_list=deployments),
            complexity_router_config=self._config(seen),
            default_model=self.default_model,
        )
        kwargs: dict[str, object] = {"metadata": {}}
        try:
            if self.stage == "classify":
                outcome = await router.aclassify("hello", None, kwargs, None, list(self.messages))
                tier = outcome.tier.value if isinstance(outcome.tier, ComplexityTier) else outcome.tier
                return Output(seen=seen, tier=tier, tier_signals=list(outcome.signals), cause=outcome.cause)
            routed = await router.async_pre_routing_hook(model="auto", request_kwargs=kwargs, messages=self.messages)
        except asyncio.CancelledError:
            return Output(seen=seen, error="cancelled")
        except ValueError as error:
            kind = "no_models" if str(error).startswith("No models configured") else "no_candidates"
            return Output(seen=seen, error=kind)
        return Output(seen=seen, model=None if routed is None else routed.model)

    def _config(self, seen: list[list[str]]) -> dict[str, object]:
        config: dict[str, object] = {
            "classifier_type": "custom",
            "classifier_plugin": Classifier(self.classifier, seen),
            "classifier_fallback": "default_model" if self.default_model_fallback else "heuristic",
            "tiers": {tier: list(models) for tier, models in self.tiers.items()},
            "plugins": [Keep(spec, seen) for spec in self.plugins],
        }
        if self.default_model is not None:
            config["default_model"] = self.default_model
        if self.timeout_ms is not None:
            config["classifier_plugin_timeout_ms"] = self.timeout_ms
        return config
