import asyncio
from dataclasses import dataclass, field
from typing import Final, Literal, TypedDict

import litellm
from litellm.constants import LITELLM_PROXY_ADMIN_NAME
from litellm.models.team import LiteLLM_TeamTableCachedObj
from litellm.proxy import proxy_server
from litellm.proxy._types import GenerateKeyRequest, GenerateKeyResponse, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints.key_management_endpoints import (
    _common_key_generation_helper,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L1172-L1562
)
from litellm.proxy.utils import PrismaClient
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter
from starlette.exceptions import HTTPException
from typing_extensions import override

CALLER: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
REQUEST: Final[TypeAdapter[GenerateKeyRequest]] = TypeAdapter(GenerateKeyRequest)
TEAM: Final[TypeAdapter[LiteLLM_TeamTableCachedObj]] = TypeAdapter(LiteLLM_TeamTableCachedObj)
MAP: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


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


class BudgetTable:
    def __init__(self, recorder: Recorder) -> None:
        self.recorder = recorder

    async def create(self, *, data: dict[str, JsonValue]) -> BudgetRow:
        if self.recorder.fail == "budget":
            raise HTTPException(status_code=500, detail={"error": "budget create failed"})
        record = BudgetRecord.model_validate(data)
        self.recorder.effects.append(
            {
                "kind": "budget_create",
                "fields": {
                    "soft_budget": record.soft_budget,
                    "model_max_budget": MAP.validate_json(record.model_max_budget),
                    "created_by": record.created_by,
                    "updated_by": record.updated_by,
                },
            }
        )
        return BudgetRow(budget_id="budget-created")


class PermissionTable:
    def __init__(self, recorder: Recorder) -> None:
        self.recorder = recorder

    async def create(self, *, data: dict[str, JsonValue]) -> PermissionRow:
        if self.recorder.fail == "permission":
            raise HTTPException(status_code=500, detail={"error": "permission create failed"})
        self.recorder.effects.append({"kind": "permission_create", "fields": data})
        return PermissionRow(object_permission_id="permission-created")


class TokenTable:
    def __init__(self, recorder: Recorder) -> None:
        self.recorder = recorder

    async def find_first(self, *, where: dict[str, JsonValue]) -> None:
        self.recorder.effects.append({"kind": "alias_lookup", "fields": where})
        return None

    async def upsert(
        self, *, where: dict[str, JsonValue], data: dict[str, JsonValue], include: dict[str, JsonValue]
    ) -> TokenRow:
        del where, include
        if self.recorder.fail == "key":
            raise HTTPException(status_code=500, detail={"error": "key insert failed"})
        stored = StoredKey.model_validate(data["create"])
        self.recorder.inserted = {
            "models": stored.models,
            "key_alias": stored.key_alias,
            "user_id": stored.user_id,
            "team_id": stored.team_id,
            "organization_id": stored.organization_id,
            "project_id": stored.project_id,
            "agent_id": stored.agent_id,
            "max_budget": stored.max_budget,
            "budget_id": stored.budget_id,
            "budget_duration": stored.budget_duration,
            "metadata": MAP.validate_json(stored.metadata),
            "tpm_limit": stored.tpm_limit,
            "rpm_limit": stored.rpm_limit,
            "max_parallel_requests": stored.max_parallel_requests,
            "tpd_limit": stored.tpd_limit,
            "allowed_routes": stored.allowed_routes,
            "key_type": stored.key_type,
            "created_by": stored.created_by,
            "updated_by": stored.updated_by,
            "object_permission_id": stored.object_permission_id,
            "spend": stored.spend,
        }
        return TokenRow(token="hash-oracle-1")


class UserTable:
    def __init__(self, recorder: Recorder, memberships: list[str]) -> None:
        self.recorder = recorder
        self.memberships = memberships

    async def find_unique(
        self, *, where: dict[str, JsonValue], include: dict[str, JsonValue]
    ) -> UserRow:
        del include
        self.recorder.effects.append({"kind": "membership_lookup", "fields": where})
        return UserRow(
            organization_memberships=[
                MembershipRow(organization_id=org) for org in self.memberships
            ]
        )


class OrgTable:
    def __init__(self, recorder: Recorder, organization: JsonValue) -> None:
        self.recorder = recorder
        self.organization = organization

    async def find_unique(self, *, where: dict[str, JsonValue]) -> OrgRow | None:
        self.recorder.effects.append({"kind": "org_lookup", "fields": where})
        if self.organization is None:
            return None
        return OrgRow.model_validate(self.organization)


class CaseDb(PrismaWrapper):
    def __init__(
        self, recorder: Recorder, organization: JsonValue, memberships: list[str]
    ) -> None:
        self.litellm_budgettable = BudgetTable(recorder)
        self.litellm_objectpermissiontable = PermissionTable(recorder)
        self.litellm_verificationtoken = TokenTable(recorder)
        self.litellm_usertable = UserTable(recorder, memberships)
        self.litellm_organizationtable = OrgTable(recorder, organization)


class FakePrisma(PrismaClient):
    def __init__(
        self, recorder: Recorder, organization: JsonValue, memberships: list[str]
    ) -> None:
        self.db = CaseDb(recorder, organization, memberships)


def response_out(response: GenerateKeyResponse) -> ResponseOut:
    return {
        "key": response.key,
        "token": response.token,
        "token_id": response.token_id,
        "max_budget": response.max_budget,
        "budget_id": response.budget_id,
    }


def run(input_value: Input) -> list[StepOut]:
    litellm.suppress_debug_info = True
    return [asyncio.run(run_step(call)) for call in input_value["calls"]]


async def run_step(call: Call) -> StepOut:
    recorder = Recorder(fail=call["fail"])
    proxy_server.prisma_client = FakePrisma(recorder, call["organization"], call["memberships"])
    proxy_server.user_api_key_cache = UserApiKeyCache()
    proxy_server.general_settings = {}
    proxy_server.llm_router = None
    proxy_server.premium_user = False
    proxy_server.litellm_proxy_admin_name = LITELLM_PROXY_ADMIN_NAME
    litellm.default_key_generate_params = call["defaults"]
    request = REQUEST.validate_python(call["body"])
    caller = CALLER.validate_python(call["caller"])
    team = None if call["team"] is None else TEAM.validate_python(call["team"])
    try:
        response = await _common_key_generation_helper(request, caller, None, team)
    except HTTPException as error:
        raised = HttpFailure.model_validate(error, from_attributes=True)
        return {
            "outcome": "error",
            "status": raised.status_code,
            "detail": raised.detail,
            "effects": recorder.effects,
            "insert": recorder.inserted,
            "response": None,
        }
    return {
        "outcome": "ok",
        "status": None,
        "detail": None,
        "effects": recorder.effects,
        "insert": recorder.inserted,
        "response": response_out(response),
    }
