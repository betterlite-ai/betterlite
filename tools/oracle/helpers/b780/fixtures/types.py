from typing import Final, NotRequired

from litellm.models.team import LiteLLM_TeamTable
from pydantic import JsonValue, TypeAdapter
from typing_extensions import TypedDict

PROXY_MODULE: Final = "litellm.proxy.proxy_server"
FLOOR_TTL: Final = 5


class Caller(TypedDict):
    user_id: str | None
    user_role: str | None


class TeamFields(TypedDict):
    team_id: str
    admins: list[str]


class RecordFields(TypedDict, total=False):
    spend: float
    max_budget: float
    budget_max_budget: float
    budget_limits: list[dict[str, JsonValue]]
    team_id: str


class Input(TypedDict):
    key: str
    body: dict[str, JsonValue]
    caller: Caller
    record: RecordFields | None
    team: TeamFields | None
    now: str
    database: NotRequired[bool]
    fail_find: NotRequired[bool]
    fail_spend: NotRequired[bool]
    fail_windows: NotRequired[bool]
    fail_redis: NotRequired[bool]


class EventFields(TypedDict):
    kind: str
    hashed: NotRequired[str]
    spend: NotRequired[float]
    windows: NotRequired[JsonValue]
    team_id: NotRequired[str]
    key: NotRequired[str]
    value: NotRequired[float | None]
    ttl: NotRequired[float | None]


class Answer(TypedDict):
    status: int
    body: JsonValue
    events: list[EventFields]


class TokenWhere(TypedDict):
    token: str


class TeamWhere(TypedDict):
    team_id: str


class WriteData(TypedDict, total=False):
    spend: float
    budget_limits: str


class PubMessage(TypedDict):
    cache_key: str
    new_value: NotRequired[float]
    ttl: NotRequired[float]


JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
TOKEN: Final[TypeAdapter[TokenWhere]] = TypeAdapter(TokenWhere)
TEAM_KEY: Final[TypeAdapter[TeamWhere]] = TypeAdapter(TeamWhere)
WRITE: Final[TypeAdapter[WriteData]] = TypeAdapter(WriteData)
PUBLISHED: Final[TypeAdapter[PubMessage]] = TypeAdapter(PubMessage)
LITELLM_TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
