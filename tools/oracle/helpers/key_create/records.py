from dataclasses import dataclass, field
from typing import Literal, TypedDict

from litellm.proxy._types import GenerateKeyResponse
from pydantic import BaseModel, ConfigDict, JsonValue


class CallerInput(TypedDict, total=False):
    user_id: str | None
    user_role: str | None
    team_id: str | None
    is_session_token: bool
    max_budget: float | None
    user_max_budget: float | None


class Call(TypedDict):
    body: JsonValue
    caller: CallerInput
    team: JsonValue
    defaults: dict[str, JsonValue] | None
    organization: JsonValue
    memberships: list[str]
    fail: str | None


class Input(TypedDict):
    calls: list[Call]


class EffectOut(TypedDict):
    kind: str
    fields: JsonValue


class ResponseOut(TypedDict):
    key: str | None
    token: str | None
    token_id: str | None
    max_budget: float | None
    budget_id: str | None


class InsertOut(TypedDict):
    models: list[str]
    key_alias: str | None
    user_id: str | None
    team_id: str | None
    organization_id: str | None
    project_id: str | None
    agent_id: str | None
    max_budget: float | None
    budget_id: str | None
    budget_duration: str | None
    metadata: dict[str, JsonValue]
    tpm_limit: int | None
    rpm_limit: int | None
    max_parallel_requests: int | None
    tpd_limit: int | None
    allowed_routes: list[str]
    key_type: str | None
    created_by: str | None
    updated_by: str | None
    object_permission_id: str | None
    spend: float


class StepOut(TypedDict):
    outcome: Literal["ok", "error"]
    status: int | None
    detail: JsonValue
    effects: list[EffectOut]
    insert: InsertOut | None
    response: ResponseOut | None


def response_out(response: GenerateKeyResponse) -> ResponseOut:
    return {
        "key": response.key,
        "token": response.token,
        "token_id": response.token_id,
        "max_budget": response.max_budget,
        "budget_id": response.budget_id,
    }


class StoredKey(BaseModel):
    models: list[str]
    key_alias: str | None
    user_id: str | None
    team_id: str | None
    organization_id: str | None
    project_id: str | None
    agent_id: str | None
    max_budget: float | None
    budget_id: str | None
    budget_duration: str | None
    metadata: str
    tpm_limit: int | None
    rpm_limit: int | None
    max_parallel_requests: int | None
    tpd_limit: int | None
    allowed_routes: list[str]
    key_type: str | None
    created_by: str | None
    updated_by: str | None
    object_permission_id: str | None
    spend: float


class BudgetRecord(BaseModel):
    soft_budget: float
    model_max_budget: str
    created_by: str
    updated_by: str


class HttpFailure(BaseModel):
    status_code: int
    detail: JsonValue


class BudgetRow(BaseModel):
    budget_id: str
    model_config = ConfigDict(extra="allow")


class PermissionRow(BaseModel):
    object_permission_id: str


class MembershipRow(BaseModel):
    organization_id: str


class UserRow(BaseModel):
    organization_memberships: list[MembershipRow]


class OrgRow(BaseModel):
    organization_id: str
    budget_id: str
    created_by: str
    updated_by: str
    model_config = ConfigDict(extra="allow")


class TokenRow(BaseModel):
    token: str
    litellm_budget_table: JsonValue = None
    created_at: JsonValue = None
    updated_at: JsonValue = None


@dataclass
class Recorder:
    fail: str | None
    effects: list[EffectOut] = field(default_factory=list[EffectOut])
    inserted: InsertOut | None = None
