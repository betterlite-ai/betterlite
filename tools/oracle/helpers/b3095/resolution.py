from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.management_endpoints.common_daily_activity import ScopeDenied
from litellm.proxy.management_endpoints.daily_activity_scopes import (
    EntityQuery,
    EntityScopeResolution,
    EntityScopeResolver,
    ResolvedScope,
)
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue

from .views import JSON, scope_object
from .wire import Caller


class Database(PrismaClient):
    def __init__(self) -> None: ...


def caller_key(caller: Caller) -> UserAPIKeyAuth:
    role = caller["user_role"]
    return UserAPIKeyAuth(
        user_id=caller["user_id"],
        user_role=None if role is None else LitellmUserRoles(role),
    )


async def dispatch_value(
    caller: Caller, resolver: EntityScopeResolver, query: EntityQuery
) -> JsonValue:
    resolution = await resolver.resolve(caller_key(caller), query, Database())
    return resolution_value(resolution)


def resolution_value(resolution: EntityScopeResolution) -> JsonValue:
    match resolution:
        case ScopeDenied(status_code=status_code, reason=reason):
            return denial_value(status_code, reason)
        case ResolvedScope():
            return resolved_value(resolution)


def denial_value(status_code: int, reason: str) -> JsonValue:
    return {"denied": {"status_code": status_code, "reason": reason}}


def resolved_value(resolved: ResolvedScope) -> JsonValue:
    return {
        "scope": scope_object(resolved.scope),
        "entity_metadata": JSON.validate_python(resolved.entity_metadata),
    }
