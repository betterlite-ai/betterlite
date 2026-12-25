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
FAILURE_MESSAGE: Final = "the scripted team_member_add failed"
Objects = tuple[
    LiteLLM_UserTable | None, LiteLLM_OrganizationTable | None, LiteLLM_EndUserTable | None,
    LiteLLM_TeamMembership | None, str | None,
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
    member_add: Literal["ok", "duplicate", "fail"]


class CachedUser(TypedDict):
    user_id: str
    user_email: str | None
    user_role: str | None
    teams: list[str]


class Principal(TypedDict):
    user_role: str | None


CACHED: Final[TypeAdapter[CachedUser]] = TypeAdapter(CachedUser)
PRINCIPAL: Final[TypeAdapter[Principal]] = TypeAdapter(Principal)
MEMBER: Final[TypeAdapter[Member]] = TypeAdapter(Member)
USER: Final[TypeAdapter[LiteLLM_UserTable]] = TypeAdapter(LiteLLM_UserTable)
ORG: Final[TypeAdapter[LiteLLM_OrganizationTable]] = TypeAdapter(LiteLLM_OrganizationTable)
TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
MEMBERSHIP: Final[TypeAdapter[LiteLLM_TeamMembership]] = TypeAdapter(LiteLLM_TeamMembership)
END_USER: Final[TypeAdapter[LiteLLM_EndUserTable]] = TypeAdapter(LiteLLM_EndUserTable)


# map_user_to_teams is unannotated in LiteLLM, so one typed view gives it a signature
class MapTeams(Protocol):
    @staticmethod
    async def map_user_to_teams(
        user_object: LiteLLM_UserTable | None, team_object: LiteLLM_TeamTable | None,
    ) -> None: ...


MAP_TEAMS: Final[MapTeams] = cast(MapTeams, JWTAuthManager)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2009-L2057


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


class RoleUpdate(Protocol):
    async def update(self, *, where: Mapping[str, str], data: Mapping[str, str]) -> None: ...


class RoleTable(RoleUpdate):
    def __init__(self, events: list[str]) -> None:
        self.events = events

    @override
    async def update(self, *, where: Mapping[str, str], data: Mapping[str, str]) -> None:
        self.events.append(f"role:{where['user_id']}:{data['user_role']}")


class Db(PrismaWrapper):
    def __init__(self, events: list[str]) -> None:
        self.events = events

    @override
    def __getattr__(self, name: str) -> RoleTable:
        if name != "litellm_usertable":
            raise AttributeError(name)
        return RoleTable(self.events)


class Client(PrismaClient):
    def __init__(self, events: list[str]) -> None:
        self.db = Db(events)


# one provisioning run: the scripted rows and writes, the four methods in authorize_jwt's order
class Run:
    def __init__(self, scenario: Scenario, events: list[str]) -> None:
        self.scenario = scenario
        self.events = events
        fields_given = scenario.get("fields")
        fields: JsonRow = {} if fields_given is None else fields_given
        ttl_given = scenario.get("cache_ttl")
        ttl = 60.0 if ttl_given is None else ttl_given
        self.cache = UserApiKeyCache(in_memory_cache=Memory(events), default_in_memory_ttl=ttl)
        database_given = scenario.get("database")
        self.client: Client | None = None if database_given is False else Client(events)
        self.handler = JWTHandler()
        self.handler.update_environment(
            prisma_client=self.client, user_api_key_cache=self.cache,
            litellm_jwtauth=LiteLLM_JWTAuth(**fields),
        )
        self.logging = ProxyLogging(user_api_key_cache=self.cache)
        object.__setattr__(handle_jwt, "get_org_object", self.org_by_id)
        object.__setattr__(handle_jwt, "get_org_object_by_alias", self.org_by_alias)
        object.__setattr__(handle_jwt, "get_user_object", self.user_object)
        object.__setattr__(handle_jwt, "get_team_membership", self.membership)
        object.__setattr__(handle_jwt, "get_end_user_object", self.end_user)
        object.__setattr__(scim_v2, "patch_team_membership", self.patch)
        object.__setattr__(team_endpoints, "team_member_add", self.team_member_add)
        claims_given = scenario.get("claims")
        self.claims: JsonRow = {} if claims_given is None else claims_given
        request_given = scenario.get("request")
        request: JsonRow = {} if request_given is None else request_given
        team_id_given = request.get("team_id")
        self.team_id = None if team_id_given is None else TEXT.validate_python(team_id_given)
        upsert_given = request.get("user_id_upsert")
        self.team_upsert = None if upsert_given is None else BOOL.validate_python(upsert_given)

    async def org_by_id(
        self, *, org_id: str, **_kwargs: JsonValue
    ) -> LiteLLM_OrganizationTable | None:
        self.events.append(f"org:{org_id}")
        given = self.scenario.get("org")
        return None if given is None else ORG.validate_python(given)

    async def org_by_alias(
        self, *, org_alias: str, **_kwargs: JsonValue
    ) -> LiteLLM_OrganizationTable | None:
        self.events.append(f"org_alias:{org_alias}")
        given = self.scenario.get("org")
        return None if given is None else ORG.validate_python(given)

    async def user_object(
        self, *, user_id: str | None, user_email: str | None, sso_user_id: str | None,
        user_id_upsert: bool, **_kwargs: JsonValue,
    ) -> LiteLLM_UserTable | None:
        user_id_text = "None" if user_id is None else user_id
        user_email_text = "None" if user_email is None else user_email
        sso_text = "None" if sso_user_id is None else sso_user_id
        upsert = str(user_id_upsert).lower()
        self.events.append(f"user:{user_id_text}:{user_email_text}:{sso_text}:{upsert}")
        given = self.scenario.get("user")
        return None if given is None else USER.validate_python(given)

    async def membership(
        self, *, user_id: str, team_id: str, **_kwargs: JsonValue
    ) -> LiteLLM_TeamMembership | None:
        self.events.append(f"membership:{user_id}:{team_id}")
        given = self.scenario.get("membership")
        return None if given is None else MEMBERSHIP.validate_python(given)

    async def end_user(
        self, *, end_user_id: str, **_kwargs: JsonValue
    ) -> LiteLLM_EndUserTable | None:
        self.events.append(f"end_user:{end_user_id}")
        given = self.scenario.get("end_user")
        return None if given is None else END_USER.validate_python(given)

    async def patch(
        self, *, user_id: str, teams_ids_to_add_user_to: list[str],
        teams_ids_to_remove_user_from: list[str], **_kwargs: JsonValue,
    ) -> None:
        added = "|".join(sorted(teams_ids_to_add_user_to))
        removed = "|".join(sorted(teams_ids_to_remove_user_from))
        self.events.append(f"patch:{user_id}:add=[{added}]:remove=[{removed}]")

    async def team_member_add(
        self, *, data: TeamMemberAddRequest, user_api_key_dict: UserAPIKeyAuth,
        **_kwargs: JsonValue,
    ) -> None:
        member = MEMBER.validate_python(data.member)
        principal = PRINCIPAL.validate_json(user_api_key_dict.model_dump_json())
        role = principal["user_role"]
        role_text = "" if role is None else role
        self.events.append(f"add:{member.user_id}:{data.team_id}:{role_text}")
        mode = self.scenario.get("member_add")
        if mode == "duplicate":
            raise ProxyException(
                message=FAILURE_MESSAGE, type=ProxyErrorTypes.team_member_already_in_team,
                param=None, code=400,
            )
        if mode == "fail":
            raise ProxyException(
                message=FAILURE_MESSAGE, type=ProxyErrorTypes.internal_server_error,
                param=None, code=500,
            )

    async def read_objects(self, info: tuple[str | None, str | None, bool | None]) -> Objects:
        user_id, user_email, valid = info
        org_id = self.handler.get_org_id(self.claims, None)  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L693
        org_alias = self.handler.get_org_alias(self.claims, None)  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L710
        end_user_id = self.handler.get_end_user_id(self.claims, None)  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L450
        return await JWTAuthManager.get_objects(
            user_id, user_email, org_id, end_user_id, self.team_id, valid,
            self.handler, self.client, self.cache, None, self.logging, "/v1/chat/completions",
            org_alias, self.team_upsert,
        )


def user_value(user: LiteLLM_UserTable) -> JsonRow:
    row = CACHED.validate_json(user.model_dump_json())
    teams: list[str] = sorted(row["teams"])
    return {
        "user_id": row["user_id"], "user_email": row["user_email"],
        "user_role": row["user_role"], "teams": JSON.validate_python(teams),
    }


def success(objects: Objects, events: list[str]) -> JsonValue:
    user, organization, end_user, membership, effective = objects
    row: JsonRow = {
        "user": None if user is None else user_value(user),
        "organization_id": None if organization is None else organization.organization_id,
        "end_user_id": None if end_user is None else end_user.user_id,
        "membership": (
            None
            if membership is None
            else {"user_id": membership.user_id, "team_id": membership.team_id}
        ),
        "effective_user_id": effective,
    }
    payload: JsonRow = {"events": JSON.validate_python(events), "objects": row}
    return payload


def failure(error: ProxyException, events: list[str]) -> JsonValue:
    row: JsonRow = {
        "status": int(error.code), "message": error.message, "type": error.type,
        "param": "None" if error.param is None else error.param, "code": error.code,
    }
    payload: JsonRow = {"events": JSON.validate_python(events), "error": row}
    return payload


async def answered(scenario: Scenario, events: list[str]) -> JsonValue:
    run = Run(scenario, events)
    try:
        info = await JWTAuthManager.get_user_info(run.handler, run.claims)  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L1753-L1763
        objects = await run.read_objects(info)
        await JWTAuthManager.sync_user_role_and_teams(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2060-L2130
            run.handler, run.claims, objects[0], run.client, run.cache)
        given = scenario.get("team")
        team = None if given is None else TEAM.validate_python(given)
        await MAP_TEAMS.map_user_to_teams(objects[0], team)
    except Exception as error:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L53-L79
        return failure(_as_proxy_exception(error), events)
    return success(objects, events)


def run(input_value: Scenario) -> JsonValue:
    events: list[str] = []
    return asyncio.run(answered(input_value, events))
