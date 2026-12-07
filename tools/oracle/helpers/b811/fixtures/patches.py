import sys
from collections.abc import Awaitable, Callable, Sequence
from types import ModuleType

import litellm
from litellm.proxy._types import LiteLLM_AuditLogs, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import model_management_endpoints, team_endpoints
from litellm.proxy.utils import PrismaClient, ProxyLogging
from litellm.router import Router
from pydantic import JsonValue

from .tables import Client, Db
from .types import AUDIT_DATA, AUTH, PROXY_MODULE, AuditRecord, CallerSpec
from .world import AuditRow, World


class CallerAnswer:
    def __init__(self, caller: UserAPIKeyAuth) -> None:
        self.caller = caller

    def __call__(self) -> UserAPIKeyAuth:
        return self.caller


class KeyCache:
    def __init__(self, world: World) -> None:
        self.world = world

    async def __call__(
        self,
        hashed_tokens: Sequence[str],
        user_api_key_cache: UserApiKeyCache,
        proxy_logging_obj: ProxyLogging | None,
    ) -> None:
        del user_api_key_cache, proxy_logging_obj
        tokens = tuple(hashed_tokens)
        if not tokens:
            return
        self.world.events.append(f"key_cache:{','.join(tokens)}")


class JwtKeys:
    def __init__(self, world: World) -> None:
        self.world = world

    async def __call__(
        self, hashed_tokens: Sequence[str], prisma_client: PrismaClient
    ) -> tuple[str, ...]:
        del prisma_client
        if not hashed_tokens:
            return ()
        keys = tuple(self.world.jwt_cache_keys)
        if keys:
            self.world.jwt_pending = True
        return keys


class CacheEvict:
    def __init__(self, world: World) -> None:
        self.world = world

    async def __call__(
        self, cache_keys: Sequence[str], user_api_key_cache: UserApiKeyCache
    ) -> None:
        del user_api_key_cache
        keys = tuple(cache_keys)
        if not keys:
            return
        if self.world.jwt_pending:
            self.world.jwt_pending = False
            self.world.events.append(f"jwt_evict:{','.join(keys)}")
            return
        self.world.events.append(f"member_evict:{','.join(keys)}")


class TeamCache:
    def __init__(self, world: World) -> None:
        self.world = world

    async def __call__(
        self,
        team_id: str,
        team_alias: str | None,
        user_api_key_cache: UserApiKeyCache,
        proxy_logging_obj: ProxyLogging | None,
    ) -> None:
        del user_api_key_cache, proxy_logging_obj
        alias = "" if team_alias is None else team_alias
        self.world.events.append(f"team_cache:{team_id}:{alias}")


class MemberSpend:
    def __init__(self, world: World) -> None:
        self.world = world

    async def __call__(
        self,
        user_id: str,
        team_id: str,
        user_api_key_cache: UserApiKeyCache,
        new_spend: float | None = None,
    ) -> None:
        del user_api_key_cache, new_spend
        self.world.events.append(f"member_spend:{team_id}:{user_id}")


class TeamModels:
    def __init__(self, world: World) -> None:
        self.world = world

    async def __call__(
        self, team_ids: list[str], prisma_client: PrismaClient, llm_router: Router | None
    ) -> list[str]:
        del prisma_client, llm_router
        self.world.events.append(f"models:{','.join(team_ids)}")
        return []


class TeamAudit:
    def __init__(self, world: World) -> None:
        self.world = world

    async def __call__(self, request_data: LiteLLM_AuditLogs) -> None:
        data = AUDIT_DATA.validate_json(request_data.model_dump_json())
        record: AuditRecord = {
            "object_id": data["object_id"],
            "changed_by": data["changed_by"],
            "changed_by_api_key": data["changed_by_api_key"],
            "before_value": data["before_value"],
            "updated_values": data["updated_values"],
        }
        self.world.audits.append(AuditRow(record["object_id"], record))


class ProxyServer(ModuleType):
    prisma_client: PrismaClient | None
    proxy_logging_obj: ProxyLogging
    user_api_key_cache: UserApiKeyCache
    llm_router: Router | None
    litellm_proxy_admin_name: str | None
    premium_user: bool
    create_audit_log_for_update: Callable[[LiteLLM_AuditLogs], Awaitable[None]]


def caller_auth(caller: CallerSpec) -> UserAPIKeyAuth:
    fields: dict[str, JsonValue] = {}
    if caller["user_id"] is not None:
        fields["user_id"] = caller["user_id"]
    if caller["user_role"] is not None:
        fields["user_role"] = caller["user_role"]
    if caller["api_key"] is not None:
        fields["api_key"] = caller["api_key"]
    if caller["team_id"] is not None:
        fields["team_id"] = caller["team_id"]
    if caller["metadata"] is not None:
        fields["metadata"] = caller["metadata"]
    if caller["team_metadata"] is not None:
        fields["team_metadata"] = caller["team_metadata"]
    return AUTH.validate_python(fields)


def install(world: World) -> None:
    litellm.store_audit_logs = world.audit_enabled
    proxy = ProxyServer(PROXY_MODULE)
    cache = UserApiKeyCache()
    proxy.prisma_client = Client(Db(world))
    proxy.proxy_logging_obj = ProxyLogging(user_api_key_cache=cache)
    proxy.user_api_key_cache = cache
    proxy.llm_router = None
    proxy.litellm_proxy_admin_name = "default_user_id"
    proxy.premium_user = True
    proxy.create_audit_log_for_update = TeamAudit(world)
    sys.modules[PROXY_MODULE] = proxy
    team_endpoints.delete_cache_key_objects = KeyCache(world)  # type: ignore[attr-defined]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L3084-L3110
    team_endpoints.delete_cache_team_object = TeamCache(world)  # type: ignore[attr-defined]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L2988-L3020
    team_endpoints.evict_and_broadcast = CacheEvict(world)  # type: ignore[attr-defined]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/auth_cache_invalidation_pubsub.py#L126-L160
    team_endpoints.invalidate_team_member_spend_state = MemberSpend(world)  # type: ignore[attr-defined]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L2872-L2985
    team_endpoints.get_jwt_key_mapping_cache_keys_for_tokens = JwtKeys(world)  # type: ignore[attr-defined]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L3843-L3857
    model_management_endpoints.delete_team_models = TeamModels(world)  # type: ignore[attr-defined]  # pyright: ignore[reportAttributeAccessIssue, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/model_management_endpoints.py#L1769-L1808
