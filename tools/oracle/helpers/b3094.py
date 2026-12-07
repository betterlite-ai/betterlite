import asyncio
from typing import Final, Literal, TypeAlias, TypedDict

from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints.common_daily_activity import ScopeDenied
from litellm.proxy.management_endpoints.daily_activity_scopes import (
    TEAM_RESOLVER,
    USER_RESOLVER,
    EntityQuery,
    EntityScopeResolution,
    EntityScopeResolver,
    ResolvedScope,
)
from litellm.proxy.utils import PrismaClient
from litellm.types.repositories.daily_activity import DailyActivityScope
from pydantic import JsonValue, TypeAdapter
from starlette.exceptions import HTTPException

JSON: Final[TypeAdapter[JsonValue]] = TypeAdapter(JsonValue)

Role: TypeAlias = Literal[
    "proxy_admin",
    "proxy_admin_viewer",
    "org_admin",
    "internal_user",
    "internal_user_viewer",
    "team",
    "customer",
]


class Caller(TypedDict):
    user_id: str | None
    user_role: Role | None


class UserQuery(TypedDict):
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    user_id: str | None
    timezone: int | None
    include_current_utc_day: bool


class TeamQuery(TypedDict):
    team_ids: str | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    exclude_team_ids: str | None
    timezone: int | None


class UserQueryCall(TypedDict):
    function: Literal["user_query"]
    query: UserQuery


class TeamQueryCall(TypedDict):
    function: Literal["team_query"]
    query: TeamQuery


class ResolveUserCall(TypedDict):
    function: Literal["resolve_user"]
    caller: Caller
    query: UserQuery


class ResolversCall(TypedDict):
    function: Literal["resolvers"]


Input: TypeAlias = UserQueryCall | TeamQueryCall | ResolveUserCall | ResolversCall


def run(input_value: Input) -> JsonValue:
    match input_value["function"]:
        case "user_query":
            user = input_value["query"]
            return query_value(
                USER_RESOLVER.query(
                    start_date=user["start_date"],
                    end_date=user["end_date"],
                    model=user["model"],
                    api_key=user["api_key"],
                    user_id=user["user_id"],
                    timezone=user["timezone"],
                    include_current_utc_day=user["include_current_utc_day"],
                )
            )
        case "team_query":
            team = input_value["query"]
            return query_value(
                TEAM_RESOLVER.query(
                    team_ids=team["team_ids"],
                    start_date=team["start_date"],
                    end_date=team["end_date"],
                    model=team["model"],
                    api_key=team["api_key"],
                    exclude_team_ids=team["exclude_team_ids"],
                    timezone=team["timezone"],
                )
            )
        case "resolve_user":
            return asyncio.run(resolve_value(input_value))
        case "resolvers":
            return resolver_value()


def query_value(query: EntityQuery) -> dict[str, JsonValue]:
    return {
        "entity_ids": optional_texts(query.entity_ids),
        "exclude_entity_ids": [*query.exclude_entity_ids],
        "api_key": query.api_key,
        "start_date": query.start_date,
        "end_date": query.end_date,
        "model": query.model,
        "timezone_offset_minutes": query.timezone_offset_minutes,
        "include_current_utc_day": query.include_current_utc_day,
    }


def optional_texts(values: tuple[str, ...] | None) -> list[JsonValue] | None:
    if values is None:
        return None
    return [*values]


async def resolve_value(call: ResolveUserCall) -> JsonValue:
    params = call["query"]
    query = USER_RESOLVER.query(
        start_date=params["start_date"],
        end_date=params["end_date"],
        model=params["model"],
        api_key=params["api_key"],
        user_id=params["user_id"],
        timezone=params["timezone"],
        include_current_utc_day=params["include_current_utc_day"],
    )
    try:
        resolution = await USER_RESOLVER.resolve(
            caller_key(call["caller"]), query, Database()
        )
    except HTTPException as error:
        return {
            "raised": {
                "status_code": error.status_code,
                "detail": JSON.validate_python(error.detail),
            }
        }
    return resolution_value(resolution)


class Database(PrismaClient):
    def __init__(self) -> None: ...


def caller_key(caller: Caller) -> UserAPIKeyAuth:
    role = caller["user_role"]
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=None if role is None else LitellmUserRoles(role),
    )


def resolution_value(resolution: EntityScopeResolution) -> JsonValue:
    match resolution:
        case ScopeDenied(status_code=status_code, reason=reason):
            return {"denied": {"status_code": status_code, "reason": reason}}
        case ResolvedScope(scope=scope, entity_metadata=entity_metadata):
            return {
                "scope": scope_object(scope),
                "entity_metadata": JSON.validate_python(entity_metadata),
            }


def scope_object(scope: DailyActivityScope) -> dict[str, JsonValue]:
    fields: list[tuple[str, JsonValue]] = [
        ("table", scope.table.value),
        ("entity_id_field", scope.entity_id_field),
        ("entity_ids", optional_texts(scope.entity_ids)),
        ("exclude_entity_ids", [*scope.exclude_entity_ids]),
        ("api_keys", optional_texts(scope.api_keys)),
        ("start_date", scope.start_date),
        ("end_date", scope.end_date),
        ("model", scope.model),
        ("timezone_offset_minutes", scope.timezone_offset_minutes),
        ("include_current_utc_day", scope.include_current_utc_day),
    ]
    return dict(fields)


def resolver_value() -> JsonValue:
    return {
        "user": resolver_object(USER_RESOLVER),
        "team": resolver_object(TEAM_RESOLVER),
    }


def resolver_object(resolver: EntityScopeResolver) -> JsonValue:
    names = resolver.operation_names
    operations: dict[str, JsonValue] = {
        "aggregated": names["aggregated"],
        "search": names["search"],
        "key_page": names["key_page"],
        "model_top_keys": names["model_top_keys"],
        "export": names["export"],
        "cache_leakage_keys": names.get("cache_leakage_keys"),
    }
    value: dict[str, JsonValue] = {}
    value["entity"] = resolver.entity
    value["table"] = resolver.table.value
    value["entity_id_field"] = resolver.entity_id_field
    value["route_prefixes"] = [*resolver.route_prefixes]
    value["tags"] = [*resolver.tags]
    value["include_entity_breakdown"] = resolver.include_entity_breakdown
    value["operation_names"] = operations
    return JSON.validate_python(value)
