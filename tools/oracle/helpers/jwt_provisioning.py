import asyncio
from collections.abc import Mapping
from typing import Final, Literal, Protocol, TypedDict, cast

from litellm.caching.in_memory_cache import InMemoryCache
from litellm.proxy._types import (
    LiteLLM_EndUserTable,
    LiteLLM_JWTAuth,
    LiteLLM_OrganizationTable,
    LiteLLM_TeamMembership,
    LiteLLM_TeamTable,
    LiteLLM_UserTable,
    Member,
    ProxyErrorTypes,
    ProxyException,
    TeamMemberAddRequest,
    UserAPIKeyAuth,
)
from litellm.proxy.auth import handle_jwt
from litellm.proxy.auth.auth_exception_handler import (
    _as_proxy_exception,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47-L79
)
from litellm.proxy.auth.handle_jwt import JWTAuthManager, JWTHandler
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints import team_endpoints
from litellm.proxy.management_endpoints.scim import scim_v2
from litellm.proxy.utils import PrismaClient, ProxyLogging
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
BOOL: Final[TypeAdapter[bool]] = TypeAdapter(bool)
FLOAT: Final[TypeAdapter[float]] = TypeAdapter(float)
JsonRow = dict[str, JsonValue]
Mode = Literal["ok", "duplicate", "fail"]
ROUTE: Final = "/v1/chat/completions"
DEFAULT_TTL: Final = 60.0
FAILURE_MESSAGE: Final = "the scripted team_member_add failed"
UserInfo = tuple[str | None, str | None, bool | None]
Objects = tuple[
    LiteLLM_UserTable | None,
    LiteLLM_OrganizationTable | None,
    LiteLLM_EndUserTable | None,
    LiteLLM_TeamMembership | None,
    str | None,
]


class Scenario(TypedDict, total=False):
    fields: JsonRow
    claims: JsonRow
    request: JsonRow
    user: JsonRow
    org: JsonRow
    membership: JsonRow
    end_user: JsonRow
    team: JsonRow
    database: bool
    cache_ttl: float
    member_add: Mode


class CachedUser(TypedDict):
    user_id: str
    user_role: str | None
    teams: list[str]


CACHED: Final[TypeAdapter[CachedUser]] = TypeAdapter(CachedUser)
USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)
ORG: Final[TypeAdapter[LiteLLM_OrganizationTable]] = TypeAdapter(LiteLLM_OrganizationTable)
TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
MEMBERSHIP: Final[TypeAdapter[LiteLLM_TeamMembership]] = TypeAdapter(LiteLLM_TeamMembership)
END_USER: Final[TypeAdapter[LiteLLM_EndUserTable]] = TypeAdapter(LiteLLM_EndUserTable)


# the four provisioning methods, typed where the class itself leaves map_user_to_teams unannotated
class Manager(Protocol):
    @staticmethod
    async def get_user_info(
        jwt_handler: JWTHandler, jwt_valid_token: JsonRow
    ) -> UserInfo: ...

    @staticmethod
    async def get_objects(
        user_id: str | None,
        user_email: str | None,
        org_id: str | None,
        end_user_id: str | None,
        team_id: str | None,
        valid_user_email: bool | None,
        jwt_handler: JWTHandler,
        prisma_client: PrismaClient | None,
        user_api_key_cache: UserApiKeyCache,
        parent_otel_span: None,
        proxy_logging_obj: ProxyLogging,
        route: str,
        org_alias: str | None = None,
        user_id_upsert: bool | None = None,
    ) -> Objects: ...

    @staticmethod
    async def sync_user_role_and_teams(
        jwt_handler: JWTHandler,
        jwt_valid_token: JsonRow,
        user_object: LiteLLM_UserTable | None,
        prisma_client: PrismaClient | None,
        user_api_key_cache: UserApiKeyCache | None = None,
    ) -> None: ...

    @staticmethod
    async def map_user_to_teams(
        user_object: LiteLLM_UserTable | None,
        team_object: LiteLLM_TeamTable | None,
    ) -> None: ...


MANAGER: Final[Manager] = cast(Manager, JWTAuthManager)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L1341-L2100


# every cache write is one event, carrying the TTL and the row the management cache receives
class Memory(InMemoryCache):
    def __init__(self, events: list[str]) -> None:
        super().__init__()
        self.events = events

    @override
    def set_cache(self, key: str, value: JsonValue, **kwargs: JsonValue) -> None:
        cached = CACHED.validate_python(value)
        ttl = FLOAT.validate_python(kwargs["ttl"])
        role = "" if cached["user_role"] is None else cached["user_role"]
        teams = "|".join(sorted(cached["teams"]))
        self.events.append(f"cache:{key}:{format(ttl, 'g')}:{teams}:{role}")


class RoleTable:
    def __init__(self, events: list[str]) -> None:
        self.events = events

    async def update(self, *, where: Mapping[str, str], data: Mapping[str, str]) -> None:
        self.events.append(f"role:{where['user_id']}:{data['user_role']}")


class Db(PrismaWrapper):
    def __init__(self, events: list[str]) -> None:
        self.events = events

    @override
    def __getattr__(self, name: str) -> RoleTable:
        if name == "litellm_usertable":
            return RoleTable(self.events)
        raise AttributeError(name)


class Client(PrismaClient):
    def __init__(self, events: list[str]) -> None:
        self.db = Db(events)


# the rows and effects a case scripts, read in LiteLLM's order and recorded as one event each, on both sides
class Script:
    def __init__(self, scenario: Scenario, events: list[str]) -> None:
        self.scenario = scenario
        self.events = events

    async def org_by_id(
        self, *, org_id: str, **kwargs: JsonValue
    ) -> LiteLLM_OrganizationTable | None:
        del kwargs
        self.events.append(f"org:{org_id}")
        given = self.scenario.get("org")
        return None if given is None else ORG.validate_python(given)

    async def org_by_alias(
        self, *, org_alias: str, **kwargs: JsonValue
    ) -> LiteLLM_OrganizationTable | None:
        del kwargs
        self.events.append(f"org_alias:{org_alias}")
        given = self.scenario.get("org")
        return None if given is None else ORG.validate_python(given)

    async def user_object(
        self,
        *,
        user_id: str | None,
        user_email: str | None,
        sso_user_id: str | None,
        user_id_upsert: bool,
        **kwargs: JsonValue,
    ) -> LiteLLM_UserTable | None:
        del kwargs
        upsert = str(user_id_upsert).lower()
        self.events.append(
            f"user:{text(user_id)}:{text(user_email)}:{text(sso_user_id)}:{upsert}"
        )
        given = self.scenario.get("user")
        return None if given is None else USER.validate_python(given)

    async def membership(
        self, *, user_id: str, team_id: str, **kwargs: JsonValue
    ) -> LiteLLM_TeamMembership | None:
        del kwargs
        self.events.append(f"membership:{user_id}:{team_id}")
        given = self.scenario.get("membership")
        return None if given is None else MEMBERSHIP.validate_python(given)

    async def end_user(
        self, *, end_user_id: str, **kwargs: JsonValue
    ) -> LiteLLM_EndUserTable | None:
        del kwargs
        self.events.append(f"end_user:{end_user_id}")
        given = self.scenario.get("end_user")
        return None if given is None else END_USER.validate_python(given)

    async def patch(
        self,
        *,
        user_id: str,
        teams_ids_to_add_user_to: list[str],
        teams_ids_to_remove_user_from: list[str],
        **kwargs: JsonValue,
    ) -> None:
        del kwargs
        added = "|".join(sorted(teams_ids_to_add_user_to))
        removed = "|".join(sorted(teams_ids_to_remove_user_from))
        self.events.append(f"patch:{user_id}:add=[{added}]:remove=[{removed}]")

    async def team_member_add(
        self,
        *,
        data: TeamMemberAddRequest,
        user_api_key_dict: UserAPIKeyAuth,
        **kwargs: JsonValue,
    ) -> None:
        del kwargs
        member = single_member(data)
        role = user_api_key_dict.user_role
        role_text = "" if role is None else role.value
        self.events.append(f"add:{member.user_id}:{data.team_id}:{role_text}")
        mode = self.scenario.get("member_add")
        if mode == "duplicate":
            raise ProxyException(
                message=FAILURE_MESSAGE,
                type=ProxyErrorTypes.team_member_already_in_team,
                param=None,
                code=400,
            )
        if mode == "fail":
            raise ProxyException(
                message=FAILURE_MESSAGE,
                type=ProxyErrorTypes.internal_server_error,
                param=None,
                code=500,
            )


# one provisioning run over the scenario's rows, the four LiteLLM methods called in authorize_jwt's order
class Run:
    def __init__(self, scenario: Scenario, events: list[str]) -> None:
        self.scenario = scenario
        fields_given = scenario.get("fields")
        fields: JsonRow = {} if fields_given is None else fields_given
        ttl_given = scenario.get("cache_ttl")
        ttl = DEFAULT_TTL if ttl_given is None else ttl_given
        self.cache = UserApiKeyCache(in_memory_cache=Memory(events), default_in_memory_ttl=ttl)
        database_given = scenario.get("database")
        self.client: Client | None = None if database_given is False else Client(events)
        self.handler = JWTHandler()
        self.handler.update_environment(
            prisma_client=self.client,
            user_api_key_cache=self.cache,
            litellm_jwtauth=LiteLLM_JWTAuth(**fields),
        )
        self.logging = ProxyLogging(user_api_key_cache=self.cache)
        self.script = Script(scenario, events)
        object.__setattr__(handle_jwt, "get_org_object", self.script.org_by_id)
        object.__setattr__(handle_jwt, "get_org_object_by_alias", self.script.org_by_alias)
        object.__setattr__(handle_jwt, "get_user_object", self.script.user_object)
        object.__setattr__(handle_jwt, "get_team_membership", self.script.membership)
        object.__setattr__(handle_jwt, "get_end_user_object", self.script.end_user)
        object.__setattr__(scim_v2, "patch_team_membership", self.script.patch)
        object.__setattr__(team_endpoints, "team_member_add", self.script.team_member_add)
        claims_given = scenario.get("claims")
        self.claims: JsonRow = {} if claims_given is None else claims_given
        request_given = scenario.get("request")
        request: JsonRow = {} if request_given is None else request_given
        self.team_id = field_text(request, "team_id")
        self.team_upsert = field_bool(request, "user_id_upsert")

    async def read_objects(self, info: UserInfo) -> Objects:
        user_id, user_email, valid = info
        org_id = self.handler.get_org_id(self.claims, None)
        org_alias = self.handler.get_org_alias(self.claims, None)
        end_user_id = self.handler.get_end_user_id(self.claims, None)
        return await MANAGER.get_objects(
            user_id=user_id,
            user_email=user_email,
            org_id=org_id,
            end_user_id=end_user_id,
            team_id=self.team_id,
            valid_user_email=valid,
            jwt_handler=self.handler,
            prisma_client=self.client,
            user_api_key_cache=self.cache,
            parent_otel_span=None,
            proxy_logging_obj=self.logging,
            route=ROUTE,
            org_alias=org_alias,
            user_id_upsert=self.team_upsert,
        )

    async def sync(self, objects: Objects) -> None:
        await MANAGER.sync_user_role_and_teams(
            self.handler, self.claims, objects[0], self.client, self.cache
        )

    async def map_teams(self, objects: Objects) -> None:
        given = self.scenario.get("team")
        team = None if given is None else TEAM.validate_python(given)
        await MANAGER.map_user_to_teams(objects[0], team)


def single_member(data: TeamMemberAddRequest) -> Member:
    if isinstance(data.member, list):
        raise ValueError("the scripted team_member_add names one member")
    return data.member


def text(value: str | None) -> str:
    return "None" if value is None else value


def field_text(row: JsonRow, key: str) -> str | None:
    value = row.get(key)
    return None if value is None else TEXT.validate_python(value)


def field_bool(row: JsonRow, key: str) -> bool | None:
    value = row.get(key)
    return None if value is None else BOOL.validate_python(value)


def user_value(user: LiteLLM_UserTable) -> JsonRow:
    return {
        "user_id": user.user_id,
        "user_email": user.user_email,
        "user_role": user.user_role,
        "teams": JSON.validate_python(sorted(user.teams)),
    }


def membership_value(membership: LiteLLM_TeamMembership) -> JsonRow:
    return {"user_id": membership.user_id, "team_id": membership.team_id}


def success(objects: Objects, events: list[str]) -> JsonValue:
    user, organization, end_user, membership, effective = objects
    row: JsonRow = {
        "user": None if user is None else user_value(user),
        "organization_id": None if organization is None else organization.organization_id,
        "end_user_id": None if end_user is None else end_user.user_id,
        "membership": None if membership is None else membership_value(membership),
        "effective_user_id": effective,
    }
    payload: JsonRow = {"events": JSON.validate_python(events), "objects": row}
    return payload


def failure(error: ProxyException, events: list[str]) -> JsonValue:
    row: JsonRow = {
        "status": int(error.code),
        "message": error.message,
        "type": error.type,
        "param": "None" if error.param is None else error.param,
        "code": error.code,
    }
    payload: JsonRow = {"events": JSON.validate_python(events), "error": row}
    return payload


async def answered(scenario: Scenario) -> JsonValue:
    events: list[str] = []
    run = Run(scenario, events)
    try:
        info = await MANAGER.get_user_info(run.handler, run.claims)
        objects = await run.read_objects(info)
        await run.sync(objects)
        await run.map_teams(objects)
    except Exception as error:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L53-L79
        return failure(_as_proxy_exception(error), events)
    return success(objects, events)


def run(input_value: Scenario) -> JsonValue:
    return asyncio.run(answered(input_value))
