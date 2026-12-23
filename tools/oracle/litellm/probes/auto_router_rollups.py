from typing import Literal

from litellm.proxy._types import SpendLogsPayload
from litellm.proxy.db.autorouter_session_rollup import AutoRouterTurnTransaction, build_autorouter_turn_transaction
from pydantic import Field, JsonValue
from typing_extensions import override

from probes.protocol import Operation, Strict

# pyright: strict, reportAny=true, reportExplicitAny=true, reportImplicitOverride=true, reportMissingTypeStubs=false


class Turn(Strict):
    request_id: str
    status: Literal["success", "failure"]
    api_key: str
    user: str
    session_id: str | None
    model: str
    model_group: str | None
    start_time: str = Field(alias="startTime")
    prompt_tokens: int
    completion_tokens: int
    spend: float
    saved_spend: float
    metadata: dict[str, JsonValue]

    def transaction(self) -> AutoRouterTurnTransaction | None:
        payload = SpendLogsPayload(
            request_id=self.request_id,
            call_type="completion",
            api_key=self.api_key,
            spend=self.spend,
            total_tokens=0,
            prompt_tokens=self.prompt_tokens,
            completion_tokens=self.completion_tokens,
            startTime=self.start_time,
            endTime=self.start_time,
            completionStartTime=None,
            model=self.model,
            model_id=None,
            model_group=self.model_group,
            mcp_namespaced_tool_name=None, billing_agent_id=None, agent_id=None,
            api_base="",
            user=self.user,
            metadata="{}",
            cache_hit="False",
            cache_key="",
            request_tags="[]",
            team_id=None, organization_id=None, end_user=None,
            requester_ip_address=None, custom_llm_provider=None,
            messages=None, response=None, proxy_server_request=None,
            session_id=self.session_id,
            request_duration_ms=None,
            status=self.status,
            litellm_call_id=None,
        )
        return build_autorouter_turn_transaction(payload, self.metadata, self.saved_spend)


class Result(Strict):
    turns: list[AutoRouterTurnTransaction | None]


class AutoRouterRollups(Operation):
    turns: list[Turn]

    @override
    def run(self) -> Result:
        return Result(turns=[turn.transaction() for turn in self.turns])
