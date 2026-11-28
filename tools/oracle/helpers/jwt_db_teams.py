import asyncio
from collections.abc import Mapping
from typing import Final, Literal, NotRequired, TypedDict

from fastapi import FastAPI, Request
from litellm.proxy._types import (
    JWTAuthBuilderResult,
    LiteLLM_JWTAuth,
    LiteLLM_TeamMembership,
    LiteLLM_TeamTable,
    LiteLLM_UserTable,
    NewTeamRequest,
    ProxyException,
    UserAPIKeyAuth,
)
from litellm.proxy.auth.auth_exception_handler import (
    _as_proxy_exception,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47-L79
)
from litellm.proxy.auth.handle_jwt import JWTAuthManager, JWTHandler
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.management_endpoints import team_endpoints
from litellm.proxy.management_endpoints.team_endpoints import new_team
from litellm.proxy.pass_through_endpoints.pass_through_endpoints import (
    InitPassThroughEndpointHelpers,
)
from litellm.proxy.utils import PrismaClient, ProxyLogging
from pydantic import BaseModel, ConfigDict, JsonValue, TypeAdapter
from typing_extensions import override

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)
TEXT: Final[TypeAdapter[str]] = TypeAdapter(str)
COMPOUND: Final[TypeAdapter[dict[str, str]]] = TypeAdapter(dict[str, str])
JsonRow = dict[str, JsonValue]
Function = Literal["admin_header", "db_teams", "header_membership", "route_allowed", "single_team"]
ENDPOINT: Final = "p1"


class Scenario(TypedDict):
    function: Function
    fields: NotRequired[JsonRow]
    teams: NotRequired[dict[str, JsonRow]]
    memberships: NotRequired[dict[str, JsonRow]]
    provisioned: NotRequired[dict[str, JsonRow]]
    route: NotRequired[str]
    route_method: NotRequired[str]
    registered_route: NotRequired[bool]
    headers: NotRequired[dict[str, str]]
    user_id: NotRequired[str | None]
    user_teams: NotRequired[list[str]]
    requested_model: NotRequired[str | None]
    enforce_team_based_model_access: NotRequired[bool | None]  # ast-grep-ignore: no-long-names
    team_id: NotRequired[str | None]
    header_value: NotRequired[str | None]
    upsert_argument: NotRequired[bool]
    database: NotRequired[bool]


class Input(TypedDict):
    scenarios: list[Scenario]


# a team or member row as LiteLLM's own pydantic models read it; extra table columns are allowed
class Row(BaseModel):
    model_config = ConfigDict(extra="allow")


# the tables the scenario answers from; every read is an event, as on the Rust side
class Table:
    def __init__(self, events: list[str], scenario: Scenario) -> None:
        self.events, self.scenario = events, scenario

    async def find_unique(self, *, where: Mapping[str, JsonValue], include: Mapping[str, bool] | None = None) -> Row | None:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2236-L2335
        found = await self.find_many(where=where, include=include)
        return found.pop() if found else None

    async def find_many(self, *, where: Mapping[str, JsonValue], include: Mapping[str, bool] | None = None) -> list[Row]:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2236-L2335
        del include
        field, value = next(iter(where.items()))
        if field == "team_id":
            team_id = TEXT.validate_python(value)
            self.events.append(f"team {team_id}")
            teams_given = self.scenario.get("teams")
            teams: dict[str, JsonRow] = {} if teams_given is None else teams_given
            row = teams.get(team_id)
        elif field == "user_id_team_id":
            compound = COMPOUND.validate_python(value)
            self.events.append(f"membership {compound['user_id']} {compound['team_id']}")
            memberships_given = self.scenario.get("memberships")
            memberships: dict[str, JsonRow] = {} if memberships_given is None else memberships_given
            row = memberships.get(f"{compound['user_id']}:{compound['team_id']}")
        else:
            raise ValueError(f"unexpected table read on {field}")
        return [] if row is None else [Row.model_validate(row)]


class Db(PrismaWrapper):
    def __init__(self, events: list[str], scenario: Scenario) -> None:
        self.events, self.scenario = events, scenario

    @override
    def __getattr__(self, name: str) -> Table:
        if name == "litellm_teamtable":
            return Table(self.events, self.scenario)
        if name == "litellm_teammembership":
            return Table(self.events, self.scenario)
        raise AttributeError(name)


class Client(PrismaClient):
    def __init__(self, events: list[str], scenario: Scenario) -> None:
        self.db = Db(events, scenario)


# stands in for team_endpoints.new_team, which _get_team_db_check imports when the upsert runs
class Provisioner:
    def __init__(self, events: list[str], scenario: Scenario) -> None:
        self.events, self.scenario = events, scenario

    async def __call__(self, data: NewTeamRequest, http_request: Request, user_api_key_dict: UserAPIKeyAuth) -> JsonRow:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L3152-L3163
        del http_request, user_api_key_dict
        team_id = data.team_id
        if team_id is None:
            raise RuntimeError("the upsert names no team")
        self.events.append(f"provision {team_id}")
        provisioned_given = self.scenario.get("provisioned")
        provisioned: dict[str, JsonRow] = {} if provisioned_given is None else provisioned_given
        row = provisioned.get(team_id)
        if row is None:
            raise RuntimeError("the scenario provisioned no team for the upsert")
        return row


def route_of(scenario: Scenario) -> str:
    given = scenario.get("route")
    return "" if given is None else given


def user_object_of(scenario: Scenario) -> LiteLLM_UserTable:
    user_id = scenario.get("user_id")
    teams = scenario.get("user_teams")
    return LiteLLM_UserTable(
        user_id="" if user_id is None else user_id, teams=[] if teams is None else teams
    )


def builder_result() -> JWTAuthBuilderResult:
    claims: JsonRow = {}
    return {  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L5143-L5158
        "is_proxy_admin": True, "team_object": None, "user_object": None,
        "end_user_object": None, "org_object": None, "token": "", "team_id": None,
        "user_id": None, "user_email": None, "end_user_id": None, "org_id": None,
        "team_membership": None, "jwt_claims": claims, "agent_id": None,
    }


def handler_of(scenario: Scenario, events: list[str], cache: UserApiKeyCache) -> tuple[Client | None, JWTHandler]:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L263
    client = None if scenario.get("database") is False else Client(events, scenario)
    handler = JWTHandler()
    fields_given = scenario.get("fields")
    fields: dict[str, JsonRow] = {} if fields_given is None else fields_given
    handler.update_environment(
        prisma_client=client, user_api_key_cache=cache, litellm_jwtauth=LiteLLM_JWTAuth(**fields)
    )
    return client, handler


def register_route(scenario: Scenario) -> None:
    InitPassThroughEndpointHelpers.clear_all_pass_through_routes()  # type: ignore[no-untyped-call]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L3145
    if scenario.get("registered_route") is not True:
        return
    method = scenario.get("route_method")
    InitPassThroughEndpointHelpers.add_exact_path_route(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/pass_through_endpoints/pass_through_endpoints.py#L2957
        app=FastAPI(), auth=True, path=route_of(scenario), target="https://oracle.invalid",
        custom_headers=None, forward_headers=None, merge_query_params=None,
        dependencies=None, cost_per_request=None, endpoint_id=ENDPOINT,
        methods=["" if method is None else method.upper()],
    )


def resolved_value(team_id: str | None, team: LiteLLM_TeamTable | None, membership: LiteLLM_TeamMembership | None) -> JsonValue:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/models/team_membership.py#L12
    row: JsonRow = {
        "team_id": team_id, "team_object_id": None if team is None else team.team_id,
        "membership_user_id": None if membership is None else membership.user_id,
        "membership_team_id": None if membership is None else membership.team_id,
    }
    return JSON.validate_python(row)


async def admin_value(scenario: Scenario, client: Client | None, cache: UserApiKeyCache, handler: JWTHandler) -> JsonValue:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2133-L2175
    result = builder_result()  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L5143-L5158
    await JWTAuthManager._attach_team_from_header_for_admin(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2133-L2175
        result,  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2133-L2175
        route_of(scenario), scenario.get("headers"), handler, client, cache, None,
        ProxyLogging(user_api_key_cache=cache), team_id_upsert=scenario.get("upsert_argument"),
    )
    team = result["team_object"]  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2133-L2175
    row: JsonRow = {"team_id": result["team_id"], "team_object_id": None if team is None else team.team_id}  # type: ignore[misc]  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2133-L2175
    return JSON.validate_python(row)


async def single_value(scenario: Scenario, client: Client | None, cache: UserApiKeyCache, handler: JWTHandler) -> JsonValue:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2178-L2233
    del handler
    team_id, team, membership = await JWTAuthManager._resolve_single_team_fallback(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2178-L2233
        user_object_of(scenario), scenario.get("user_id"), client, cache, None,
        ProxyLogging(user_api_key_cache=cache), scenario.get("upsert_argument"),
    )
    return resolved_value(team_id, team, membership)


async def db_value(scenario: Scenario, client: Client | None, cache: UserApiKeyCache, handler: JWTHandler) -> JsonValue:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2236-L2335
    team_id, team, membership = await JWTAuthManager._resolve_db_team_fallback(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2236-L2335
        user_object_of(scenario), scenario.get("user_id"), scenario.get("requested_model"),
        route_of(scenario), handler, scenario.get("enforce_team_based_model_access") is True,
        scenario.get("upsert_argument") is True, client, cache, None,
        ProxyLogging(user_api_key_cache=cache), request_method=scenario.get("route_method"),
    )
    return resolved_value(team_id, team, membership)


def route_value(scenario: Scenario, handler: JWTHandler) -> JsonValue:
    allowed = JWTAuthManager._is_team_route_allowed(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2338-L2355
        route=route_of(scenario), request_method=scenario.get("route_method"), jwt_handler=handler,
    )
    return JSON.validate_python({"allowed": allowed})  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2338-L2355


def header_value(scenario: Scenario) -> JsonValue:
    team_id = scenario.get("team_id")
    sent = scenario.get("header_value")
    JWTAuthManager._validate_header_team_in_db_membership(  # noqa: SLF001  # pyright: ignore[reportPrivateUsage, reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2374-L2388
        "" if team_id is None else team_id, user_object_of(scenario), "" if sent is None else sent,
    )
    return JSON.validate_python({"ok": True})  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2374-L2388


async def function_value(scenario: Scenario, client: Client | None, cache: UserApiKeyCache, handler: JWTHandler) -> JsonValue:  # noqa: E501  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/handle_jwt.py#L2133-L2388
    function = scenario["function"]
    if function == "admin_header":
        return await admin_value(scenario, client, cache, handler)
    if function == "single_team":
        return await single_value(scenario, client, cache, handler)
    if function == "db_teams":
        return await db_value(scenario, client, cache, handler)
    if function == "route_allowed":
        return route_value(scenario, handler)
    return header_value(scenario)


def success(value: JsonValue, events: list[str]) -> JsonValue:
    row: JsonRow = {"events": JSON.validate_python(events), "value": value}
    return JSON.validate_python(row)


def failure(error: ProxyException, events: list[str]) -> JsonValue:
    row: JsonRow = {
        "status": int(error.code), "message": error.message, "type": error.type,
        "param": "None" if error.param is None else error.param, "code": error.code,
    }
    payload: JsonRow = {"error": JSON.validate_python(row), "events": JSON.validate_python(events)}
    return JSON.validate_python(payload)


async def answered(scenario: Scenario) -> JsonValue:
    events: list[str] = []
    cache = UserApiKeyCache()
    client, handler = handler_of(scenario, events, cache)
    register_route(scenario)
    team_endpoints.new_team = Provisioner(events, scenario)  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L3152-L3163
    try:
        value = await function_value(scenario, client, cache, handler)
    except Exception as error:  # noqa: BLE001  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47-L79
        return failure(_as_proxy_exception(error), events)
    finally:
        team_endpoints.new_team = new_team  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/team_endpoints.py#L1330-L1337
    return success(value, events)


async def answered_all(input_value: Input) -> JsonRow:
    answers = [await answered(scenario) for scenario in input_value["scenarios"]]
    return {"scenarios": answers}


def run(input_value: Input) -> JsonValue:
    answers = asyncio.run(answered_all(input_value))
    return JSON.validate_python(answers)
