import asyncio
import sys
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

from fastapi import HTTPException
from litellm.proxy.management_endpoints.auto_router_endpoints import get_auto_router_availability
from litellm.proxy.management_helpers.auto_router_availability import build_auto_router_catalog
from litellm.router_utils.auto_router_model_naming import validate_complexity_router_config_write
from litellm.types.management_endpoints import auto_router_endpoints as wire
from typing_extensions import override

from probes.auto_router_access import ACTOR, TeamInput, cached_team
from probes.protocol import Operation, ProbeError, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false


class Output(Strict):
    status: int = 200
    verdict: wire.ComplexityRouterConfigValidationResponse | None = None
    view: wire.AutoRouterAvailabilityResponse | None = None


class RouterPreviewValidation(Operation):
    body: str
    user: str | None = None
    pad: bool = False

    @override
    def run(self) -> Strict:
        body = self.body.ljust(1_048_577) if self.pad else self.body
        if self.user is None:
            data = wire.ComplexityRouterConfigValidationRequest.model_validate_json(body)
            error = validate_complexity_router_config_write(data.complexity_router_config)
            result = wire.ComplexityRouterConfigValidationResponse(valid=error is None, error=error)
            return Output(verdict=result)
        request = wire.AutoRouterAvailabilityRequest.model_validate_json(body)
        actor = ACTOR.validate_python({"user_id": self.user, "user_role": "internal_user", "team_id": "t"})
        if request.team_id is None:
            raise ProbeError("invalid_request", "Missing team fixture")
        team = cached_team(TeamInput(team_id=request.team_id, members=["me", "other"]))
        table = SimpleNamespace(find_unique=AsyncMock(return_value=team))
        config = {"code_keywords": ["custom"]}
        params = {"model": "auto_router/complexity_router", "complexity_router_config": config}
        saved = {"model_id": "saved", "created_by": "me", "model_info": {"team_id": "t"}, "litellm_params": params}
        proxy = SimpleNamespace(
            prisma_client=SimpleNamespace(db=SimpleNamespace(litellm_teamtable=table)),
            premium_user=True,
            llm_router=SimpleNamespace(config_deployments=Mock(return_value=())),
            proxy_config=SimpleNamespace(auto_router_db_catalog=build_auto_router_catalog([saved])),
            heuristic_v1_tuning_baselines={},
            _license_check=SimpleNamespace(auto_router_capability_limit=Mock(return_value=1)),
        )
        with patch.dict(sys.modules, {"litellm.proxy.proxy_server": proxy}):
            try:
                view = asyncio.run(get_auto_router_availability(request, actor))
            except HTTPException as error_response:
                return Output(status=error_response.status_code)
        return Output(view=view)
