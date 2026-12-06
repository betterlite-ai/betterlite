import sys
import types
from typing import Final

from litellm.models.organization_membership import LiteLLM_OrganizationMembershipTable
from litellm.models.user import LiteLLM_UserTable
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from pydantic import JsonValue
from typing_extensions import override

from .models import FIXED_TIME, JSON, PROXY_MODULE, Call


# a stored team row: Prisma hands the endpoints a model whose metadata is this mapping
class StoreRow:
    def __init__(self, fields: dict[str, JsonValue]) -> None:
        self.fields = fields
        self.team_id = str(fields["team_id"])

    @property
    def metadata(self) -> dict[str, JsonValue]:
        value = self.fields.get("metadata")
        return value if isinstance(value, dict) else {}

    def model_dump(self) -> dict[str, JsonValue]:
        return dict(self.fields)


class TeamTable:
    def __init__(self, rows: list[StoreRow]) -> None:
        self.rows = rows

    def find(self, team_id: str) -> StoreRow | None:
        for row in self.rows:
            if row.team_id == team_id:
                return row
        return None

    async def update(
        self,
        *,
        where: dict[str, str],
        data: dict[str, str],
        include: dict[str, bool],
    ) -> StoreRow | None:
        del include
        row = self.find(where["team_id"])
        if row is None:
            return None
        stored = JSON.validate_json(data["metadata"])
        if not isinstance(stored, dict):
            raise RuntimeError("stored metadata is not an object")
        row.fields["metadata"] = stored
        return row


class FakeUserTable:
    def __init__(self, users: dict[str, LiteLLM_UserTable]) -> None:
        self.users = users

    async def find_unique(
        self,
        *,
        where: dict[str, str],
        include: dict[str, bool] | None = None,
    ) -> LiteLLM_UserTable | None:
        del include
        return self.users.get(where["user_id"])


class FakeDb:
    def __init__(self, table: TeamTable, users: FakeUserTable) -> None:
        self.litellm_teamtable = table
        self.litellm_usertable = users


class FakePrisma:
    def __init__(self, table: TeamTable, users: FakeUserTable) -> None:
        self.db = FakeDb(table, users)

    async def get_data(
        self,
        team_id: str | None = None,
        user_id: str | None = None,
        table_name: str | None = None,
        query_type: str = "find_unique",
        **kwargs: object,
    ) -> StoreRow | None:
        del user_id, query_type, kwargs
        if table_name == "team" and team_id is not None:
            return self.db.litellm_teamtable.find(team_id)
        return None


class ServiceLogging:
    async def async_service_success_hook(self, **_kwargs: object) -> None:
        return None

    async def async_service_failure_hook(self, **_kwargs: object) -> None:
        return None


class MemoryCache:
    def delete_cache(self, key: str) -> None:
        del key


# the internal usage cache the team refresh clears, with no Redis behind it
class UsageCache:
    def __init__(self) -> None:
        self.in_memory_cache = MemoryCache()
        self.redis_cache: None = None
        self.dual_cache = self

    async def async_delete_cache(self, **_kwargs: object) -> None:
        return None


class ProxyLogging:
    def __init__(self) -> None:
        self.service_logging_obj = ServiceLogging()
        self.internal_usage_cache = UsageCache()


# the proxy module both endpoints read their database and cache from
class ProxyServer(types.ModuleType):
    def __init__(self, name: str) -> None:
        super().__init__(name)
        self.prisma_client: FakePrisma | None = None
        self.proxy_logging_obj = ProxyLogging()
        self.user_api_key_cache: UserApiKeyCache | None = None
        self.litellm_proxy_admin_name: str = "default_user_id"
        self.premium_user: bool = False
        self.master_key: str = "b057-oracle-master-key"
        self.general_settings: dict[str, JsonValue] = {}


PROXY: Final = ProxyServer(PROXY_MODULE)
sys.modules[PROXY_MODULE] = PROXY


# the cache refresh effect fails after the row is written, with the Rust side's own cache error text
class BrokenCache(UserApiKeyCache):
    @override
    async def async_set_cache(
        self,
        key: str | None,
        value: object,
        local_only: bool = False,
        **_kwargs: object,
    ) -> None:
        del key, value, local_only
        raise RuntimeError("the spend 0 has no finite cache form")


def table_for(call: Call) -> TeamTable:
    team = call["team"]
    if team is None:
        return TeamTable([])
    fields: dict[str, JsonValue] = dict(team)
    fields["team_id"] = call["team_id"]
    return TeamTable([StoreRow(fields)])


# the caller's row in the user table, with an org-admin membership when the case says so
def user_for(call: Call) -> LiteLLM_UserTable:
    team = call["team"]
    organization = None if team is None else team.get("organization_id")
    memberships: list[LiteLLM_OrganizationMembershipTable] = []
    if call["caller"]["org_admin"] and isinstance(organization, str):
        memberships.append(
            LiteLLM_OrganizationMembershipTable(
                user_id=call["caller"]["user_id"],
                organization_id=organization,
                user_role="org_admin",
                created_at=FIXED_TIME,
                updated_at=FIXED_TIME,
            )
        )
    return LiteLLM_UserTable(
        user_id=call["caller"]["user_id"],
        organization_memberships=memberships,
    )
