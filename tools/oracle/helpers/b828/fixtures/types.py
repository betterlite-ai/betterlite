from datetime import datetime
from typing import Final, Literal, TypedDict

from litellm.models.budget import LiteLLM_BudgetTable
from litellm.models.user import LiteLLM_UserTable
from pydantic import BaseModel, JsonValue, TypeAdapter

CREATED_AT: Final = datetime.fromisoformat("2026-01-01T00:00:00")
UPDATED_AT: Final = datetime.fromisoformat("2026-01-01T00:00:01")


class Caller(TypedDict):
    user_id: str | None
    user_role: str | None


class Seed(TypedDict):
    organizations: list[str]
    users: list[dict[str, JsonValue]]
    memberships: list[dict[str, JsonValue]]
    budgets: list[dict[str, JsonValue]]


class Input(TypedDict):
    endpoint: Literal["add", "update", "delete"]
    database: bool
    caller: Caller
    seed: Seed
    request: JsonValue


class Answer(TypedDict):
    status: int
    body: JsonValue
    state: JsonValue | None


class MembershipSeed(BaseModel):
    user_id: str
    organization_id: str
    user_role: str | None = None
    spend: float = 0.0
    budget_id: str | None = None


class MembershipRow(BaseModel):
    user_id: str
    organization_id: str
    user_role: str | None = None
    spend: float = 0.0
    budget_id: str | None = None
    created_at: datetime
    updated_at: datetime
    user: LiteLLM_UserTable | None = None
    organization: JsonValue = None
    litellm_budget_table: LiteLLM_BudgetTable | None = None


class CompoundKey(BaseModel):
    user_id: str
    organization_id: str


class MembershipWhere(BaseModel):
    user_id_organization_id: CompoundKey


class MembershipWrite(BaseModel):
    organization_id: str
    user_id: str
    user_role: str | None = None


class MembershipUpdate(BaseModel):
    user_role: str | None = None
    budget_id: str | None = None


class UserWhere(BaseModel):
    user_id: str | None = None
    user_email: str | None = None


class OrganizationWhere(BaseModel):
    organization_id: str


class BudgetWhere(BaseModel):
    budget_id: str


class OrganizationRow(BaseModel):
    organization_id: str


USER_MODEL: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)
BUDGET_MODEL: Final[TypeAdapter[LiteLLM_BudgetTable]] = TypeAdapter(LiteLLM_BudgetTable)
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
