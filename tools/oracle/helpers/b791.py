import asyncio
import contextlib
import io
from collections.abc import Awaitable, Callable, Mapping, Sequence
from typing import Final, Literal, TypeAlias, TypedDict, cast

from litellm.proxy import proxy_server
from litellm.proxy._types import (
    LiteLLM_TeamMembership,
    LiteLLM_TeamTable,
    LiteLLM_UserTable,
    LiteLLM_VerificationToken,
    LitellmUserRoles,
    ProxyException,
    TeamListResponseObject,
    UserAPIKeyAuth,
    UserInfoResponse,
    UserInfoV2Response,
)
from litellm.proxy.management_endpoints import team_endpoints
from litellm.proxy.management_endpoints.internal_user_endpoints import (
    user_info,
    user_info_v2,
)
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter
from starlette.requests import Request

JSON: Final = TypeAdapter(JsonValue)

Role: TypeAlias = Literal[
    "proxy_admin",
    "proxy_admin_viewer",
    "org_admin",
    "internal_user",
    "internal_user_viewer",
    "team",
    "customer",
]

V1Endpoint: TypeAlias = Callable[
    [Request, str | None, UserAPIKeyAuth], Awaitable[UserInfoResponse]
]
V2Endpoint: TypeAlias = Callable[
    [Request, str | None, UserAPIKeyAuth], Awaitable[UserInfoV2Response]
]

USER_INFO: Final[V1Endpoint] = cast(V1Endpoint, user_info)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L934-L1005
USER_INFO_V2: Final[V2Endpoint] = cast(V2Endpoint, user_info_v2)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/internal_user_endpoints.py#L1074-L1170


class Caller(TypedDict):
    user_id: str | None
    user_role: Role | None


class Call(TypedDict):
    endpoint: Literal["v1", "v2"]
    caller: Caller
    query: str | None
    database: bool
    users: list[dict[str, JsonValue]]
    keys: list[dict[str, JsonValue]]
    teams: list[dict[str, JsonValue]]
    admin_rows: dict[str, JsonValue] | None
    listed_teams: list[dict[str, JsonValue]]
    listed_failure: str | None
    master_key_hash: str | None
    disable_master_key_return: bool


class Input(TypedDict):
    calls: list[Call]


DataAnswer: TypeAlias = (
    LiteLLM_UserTable
    | list[LiteLLM_VerificationToken]
    | list[LiteLLM_TeamTable]
    | None
)


class UserTable:
    def __init__(self, users: Sequence[LiteLLM_UserTable]) -> None:
        self.users = tuple(users)

    async def find_unique(
        self, *, where: Mapping[str, str], include: Mapping[str, bool] | None = None
    ) -> LiteLLM_UserTable | None:
        del include
        await asyncio.sleep(0)
        return next((user for user in self.users if user.user_id == where["user_id"]), None)


class TeamTable:
    def __init__(self, teams: Sequence[LiteLLM_TeamTable]) -> None:
        self.teams = tuple(teams)

    async def find_many(
        self, *, where: Mapping[str, Mapping[str, Sequence[str]]]
    ) -> Sequence[LiteLLM_TeamTable]:
        await asyncio.sleep(0)
        team_ids = where["team_id"]["in"]
        return [team for team in self.teams if team.team_id in team_ids]


class FakeWrapper:
    def __init__(
        self, users: UserTable, teams: TeamTable, admin_rows: Mapping[str, JsonValue] | None
    ) -> None:
        self.litellm_usertable = users
        self.litellm_teamtable = teams
        self.admin_rows = admin_rows

    async def query_raw(self, sql_query: str) -> Sequence[Mapping[str, JsonValue]]:
        del sql_query
        await asyncio.sleep(0)
        if self.admin_rows is None:
            empty: Mapping[str, JsonValue] = {"teams": [], "keys": []}
            return [empty]
        return [self.admin_rows]


class FakePrismaClient:
    def __init__(
        self,
        wrapper: FakeWrapper,
        users: Sequence[LiteLLM_UserTable],
        keys: Sequence[LiteLLM_VerificationToken],
        teams: Sequence[LiteLLM_TeamTable],
    ) -> None:
        self.db = wrapper
        self.users = tuple(users)
        self.keys = tuple(keys)
        self.teams = tuple(teams)

    async def get_data(
        self,
        *,
        user_id: str | None = None,
        table_name: str | None = None,
        query_type: str = "find_unique",
        team_id_list: Sequence[str] | None = None,
    ) -> DataAnswer:
        del query_type
        await asyncio.sleep(0)
        if table_name == "key":
            return [key for key in self.keys if key.user_id == user_id]
        if table_name == "team":
            wanted = () if team_id_list is None else tuple(team_id_list)
            return [team for team in self.teams if team.team_id in wanted]
        return next((user for user in self.users if user.user_id == user_id), None)


class ListedTeams:
    def __init__(self, entries: Sequence[dict[str, JsonValue]], failure: str | None) -> None:
        self.entries = tuple(entries)
        self.failure = failure

    async def __call__(
        self,
        http_request: Request,
        user_id: str | None = None,
        organization_id: str | None = None,
        user_api_key_dict: UserAPIKeyAuth | None = None,
    ) -> list[TeamListResponseObject]:
        del http_request, user_id, organization_id, user_api_key_dict
        await asyncio.sleep(0)
        if self.failure is not None:
            raise RuntimeError(self.failure)
        memberships: list[LiteLLM_TeamMembership] = []
        keys: list[JsonValue] = []
        return [
            TeamListResponseObject.model_validate(  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4879-L4881
                {**entry, "team_memberships": memberships, "keys": keys}  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/team_membership.py#L12
            )
            for entry in self.entries
        ]


def request_for(query: str | None) -> Request:
    query_string = b"" if query is None else query.encode()
    headers: list[tuple[bytes, bytes]] = [(b"host", b"testserver")]
    scope: dict[str, str | bytes | list[tuple[bytes, bytes]]] = {
        "type": "http",
        "method": "GET",
        "path": "/user/info",
        "query_string": query_string,
        "headers": headers,
    }
    return Request(scope=scope)


def client_for(call: Call) -> FakePrismaClient | None:
    if not call["database"]:
        return None
    users = [LiteLLM_UserTable.model_validate(row) for row in call["users"]]  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/user.py#L19
    keys = [LiteLLM_VerificationToken.model_validate(row) for row in call["keys"]]  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/verification_token.py#L16
    teams = [LiteLLM_TeamTable.model_validate(row) for row in call["teams"]]  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/team.py#L86
    wrapper = FakeWrapper(UserTable(users), TeamTable(teams), call["admin_rows"])
    return FakePrismaClient(wrapper, users, keys, teams)


def caller_key(caller: Caller) -> UserAPIKeyAuth:
    role = caller["user_role"]
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=None if role is None else LitellmUserRoles(role),
    )


def raised(error: ProxyException) -> JsonValue:
    body: dict[str, JsonValue] = {
        "message": error.message,
        "type": error.type,
        "param": error.param,
        "code": error.code,
    }
    status_code = int(error.code) if error.code.isdigit() else 500
    answer: dict[str, JsonValue] = {
        "raised": {"status_code": status_code, "error": body},
    }
    return JSON.validate_python(answer)


async def call_answer(call: Call) -> JsonValue:
    request = request_for(call["query"])
    bound = request.query_params.get("user_id")
    auth = caller_key(call["caller"])
    client: Final = cast(PrismaClient | None, client_for(call))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2609
    proxy_server.prisma_client = client
    proxy_server.general_settings = {
        "disable_master_key_return": call["disable_master_key_return"],
    }
    proxy_server.litellm_master_key_hash = call["master_key_hash"]  # type: ignore[assignment]  # pyright: ignore[reportAssignmentType, reportAttributeAccessIssue]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2650
    team_endpoints.list_team = ListedTeams(call["listed_teams"], call["listed_failure"])  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L5857-L5864
    response: UserInfoResponse | UserInfoV2Response
    try:
        if call["endpoint"] == "v1":
            response = await USER_INFO(request, bound, auth)
        else:
            response = await USER_INFO_V2(request, bound, auth)
    except ProxyException as error:  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L4325
        return raised(error)
    return JSON.validate_json(response.model_dump_json())


def run(input_value: Input) -> JsonValue:
    with contextlib.redirect_stdout(io.StringIO()):
        answers = [asyncio.run(call_answer(call)) for call in input_value["calls"]]
    return JSON.validate_python(answers)
