import asyncio
from dataclasses import dataclass
from typing import Final, Protocol, TypedDict, cast

import litellm
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy import proxy_server
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints.key_management_endpoints import key_aliases
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter

CALLER: Final[TypeAdapter[UserAPIKeyAuth]] = TypeAdapter(UserAPIKeyAuth)
USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)
_JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)


class CallerInput(TypedDict):
    user_id: str | None
    user_role: str | None


class UserRowInput(TypedDict):
    user_id: str
    teams: list[str]


class CallInput(TypedDict):
    caller: CallerInput
    user_row: UserRowInput | None
    page: int
    size: int
    search: str | None
    team_id: str | None
    total_count: int
    alias_rows: list[str]


class Input(TypedDict):
    calls: list[CallInput]


class AliasesAnswer(TypedDict):
    aliases: list[str]
    total_count: int
    current_page: int
    total_pages: int
    size: int


class AliasesEndpoint(Protocol):
    async def __call__(
        self,
        *,
        user_api_key_dict: UserAPIKeyAuth,
        page: int = 1,
        size: int = 50,
        search: str | None = None,
        team_id: str | None = None,
    ) -> AliasesAnswer:
        ...


class RecordedQuery(TypedDict):
    sql: str
    params: list[JsonValue]


# management_endpoint_wrapper is untyped, so the decorated endpoint needs its shape declared
KEY_ALIASES: Final[AliasesEndpoint] = cast(  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/utils.py#L755-L763
    AliasesEndpoint,
    key_aliases,
)


# the user row the endpoint's non-admin scope reads through the UserRepository
@dataclass
class CaseUserTable:
    row: LiteLLM_UserTable | None

    async def find_unique(
        self,
        *,
        where: dict[str, str],
        include: dict[str, bool] | None = None,
    ) -> LiteLLM_UserTable | None:
        del include
        if self.row is None or self.row.user_id != where["user_id"]:
            return None
        return self.row


# the two raw reads key_aliases makes: the count query and the alias page, both recorded in order
class CaseDb(PrismaWrapper):
    def __init__(
        self,
        user: CaseUserTable,
        total_count: int,
        alias_rows: list[str],
    ) -> None:
        self.litellm_usertable = user
        self.total_count = total_count
        self.alias_rows = alias_rows
        self.queries: list[RecordedQuery] = []

    async def query_raw(self, sql: str, *params: JsonValue) -> list[dict[str, JsonValue]]:
        self.queries.append({"sql": sql, "params": list(params)})
        if sql.startswith("SELECT COUNT(*)"):
            return [{"count": self.total_count}]
        return [{"key_alias": alias} for alias in self.alias_rows]


class CasePrisma(PrismaClient):
    def __init__(self, database: CaseDb) -> None:
        self.db = database


def _caller_record(caller: CallerInput) -> UserAPIKeyAuth:
    fields = {"user_id": caller["user_id"], "user_role": caller["user_role"]}
    return CALLER.validate_python(fields)


async def _call_outcome(call: CallInput) -> JsonValue:
    user_row = None if call["user_row"] is None else USER.validate_python(call["user_row"])
    database = CaseDb(
        CaseUserTable(row=user_row),
        call["total_count"],
        call["alias_rows"],
    )
    client = CasePrisma(database)
    proxy_server.prisma_client = client
    response = await KEY_ALIASES(
        user_api_key_dict=_caller_record(call["caller"]),
        page=call["page"],
        size=call["size"],
        search=call["search"],
        team_id=call["team_id"],
    )
    answer = {
        "value": response,
        "error": None,
        "warnings": [],
        "effects": database.queries,
    }
    return _JSON.validate_python(answer)


def run(input_value: Input) -> JsonValue:
    litellm.suppress_debug_info = True
    outcomes: list[JsonValue] = [
        asyncio.run(_call_outcome(call)) for call in input_value["calls"]
    ]
    return _JSON.validate_python(outcomes)
