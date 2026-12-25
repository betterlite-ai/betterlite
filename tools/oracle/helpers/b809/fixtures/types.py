from collections.abc import Awaitable
from typing import Final, Literal, NotRequired, Protocol, TypedDict

from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import ResetSpendRequest, TeamMemberResetBudgetResponse, UserAPIKeyAuth
from pydantic import JsonValue, TypeAdapter

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
COUNTER_KEY: Final = "spend:team_member:{user_id}:{team_id}"
FLOOR_TTL: Final = 5
JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
AUTH: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
BUDGET_RESULT: Final[TypeAdapter[TeamMemberResetBudgetResponse]] = TypeAdapter(
    TeamMemberResetBudgetResponse
)
SPEND: Final[TypeAdapter[float]] = TypeAdapter(float)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)


class SpendResetFunction(Protocol):
    def __call__(
        self,
        *,
        team_id: str,
        user_id: str,
        data: ResetSpendRequest,
        user_api_key_dict: UserAPIKeyAuth,
    ) -> Awaitable[JsonValue]: ...


class BudgetResetFunction(Protocol):
    def __call__(
        self,
        *,
        team_id: str,
        user_id: str,
        user_api_key_dict: UserAPIKeyAuth,
    ) -> Awaitable[JsonValue]: ...


class CallerSeed(TypedDict):
    user_id: NotRequired[str]
    user_role: NotRequired[str]


class TeamSeed(TypedDict):
    member_budget_id: NotRequired[str]


class MembershipSeed(TypedDict):
    spend: NotRequired[float | None]
    budget_id: NotRequired[str | None]
    max_budget: NotRequired[float | None]


class Call(TypedDict):
    endpoint: Literal["spend", "budget"]
    database: NotRequired[bool]
    allowed: NotRequired[bool]
    caller: CallerSeed
    team_id: str
    user_id: str
    team: TeamSeed
    membership: NotRequired[MembershipSeed | None]
    budgets: NotRequired[list[str]]
    body: NotRequired[JsonValue]


class Answer(TypedDict):
    status: int
    detail: JsonValue
    spend_writes: list[float]
    budget_writes: list[str | None]
    budget_reads: list[str]
    member_reads: list[bool]
    counter: float | None


class BudgetLink(TypedDict):
    connect: NotRequired[dict[str, str]]
    disconnect: NotRequired[bool]


BUDGET_LINK: Final[TypeAdapter[BudgetLink]] = TypeAdapter(BudgetLink)
CALL: Final[TypeAdapter[Call]] = TypeAdapter(Call)
