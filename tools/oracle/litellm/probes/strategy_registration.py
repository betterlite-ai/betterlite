from litellm.router import Router
from litellm.types.router import Deployment
from pydantic import Field, JsonValue
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false


class Upsert(Strict):
    upsert: dict[str, JsonValue]


class Delete(Strict):
    delete: str


class Slot(Strict):
    model_name: str
    tags: list[str]
    default_model: str | None


class Snapshot(Strict):
    auto: list[Slot]
    complexity: list[Slot]
    quality: list[Slot]
    adaptive: list[Slot]


class Output(Strict):
    snapshots: list[Snapshot]


# each registry in model_name order, every (model_name, tags) slot with the default model its router answers with
def snapshot(router: Router) -> Snapshot:
    return Snapshot(
        auto=[
            Slot(model_name=name, tags=list(entry.tags), default_model=None)
            for name in sorted(router.auto_routers)
            for entry in router.auto_routers[name]
        ],
        complexity=[
            Slot(model_name=name, tags=list(entry.tags), default_model=entry.strategy.config.default_model)
            for name in sorted(router.complexity_routers)
            for entry in router.complexity_routers[name]
        ],
        quality=[
            Slot(model_name=name, tags=list(entry.tags), default_model=entry.strategy.config.default_model)
            for name in sorted(router.quality_routers)
            for entry in router.quality_routers[name]
        ],
        adaptive=[
            Slot(model_name=name, tags=list(entry.tags), default_model=None)
            for name in sorted(router.adaptive_routers)
            for entry in router.adaptive_routers[name]
        ],
    )


class StrategyRegistration(Operation):
    model_list: list[dict[str, JsonValue]]
    steps: list[Upsert | Delete] = Field(default_factory=list)

    @override
    def run(self) -> Output:
        router = Router(model_list=self.model_list, ignore_invalid_deployments=True)
        snapshots = [snapshot(router)]
        for step in self.steps:
            if isinstance(step, Upsert):
                _ = router.upsert_deployment(Deployment.model_validate(step.upsert))
            else:
                _ = router.delete_deployment(id=step.delete)
            snapshots.append(snapshot(router))
        return Output(snapshots=snapshots)
