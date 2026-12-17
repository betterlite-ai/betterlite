# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false

import asyncio
from typing import Annotated, Final

from fastapi import HTTPException
from litellm.proxy.management_endpoints.router_weights import validate_router_settings_weights
from litellm.router_strategy.simple_shuffle import simple_shuffle
from pydantic import Field, JsonValue, TypeAdapter
from typing_extensions import override

from probes.protocol import Operation, Strict
from probes.single_candidate import Deployment

SETTINGS: Final = TypeAdapter(dict[str, JsonValue])


class Output(Strict):
    status: int
    selected: str | None = None


class RouterWeights(Operation):
    settings: str
    padding: Annotated[int, Field(ge=0, le=1048577)] = 0
    deployments: list[Deployment] = Field(default_factory=list)

    @override
    def run(self) -> Output:
        settings = SETTINGS.validate_json(self.settings + " " * self.padding)
        if not self.deployments:
            try:
                asyncio.run(
                    validate_router_settings_weights(settings, team_id=None, prisma_client=None, llm_router=None),
                )
            except HTTPException as error:
                return Output(status=error.status_code)
            return Output(status=200)
        rows: list[dict[str, JsonValue]] = [
            {"model_info": {"id": row.id}, "litellm_params": {"weight": row.weight, "rpm": row.rpm, "tpm": row.tpm}}
            for row in self.deployments
        ]
        chosen = simple_shuffle(str, rows, "g", {"_router_weights": settings.get("weights")})
        return Output(status=200, selected=self.deployments[rows.index(chosen)].id)
