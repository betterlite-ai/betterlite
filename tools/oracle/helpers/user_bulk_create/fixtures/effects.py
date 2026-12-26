import asyncio
import json
from collections.abc import Callable
from dataclasses import dataclass
from typing import Final, Literal, TypedDict, Unpack

from fastapi import Request
from litellm.proxy._types import LiteLLM_TeamTable, OrganizationMemberAddRequest, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter

from .state import State


class UserIdentity(TypedDict):
    user_id: str


class OrgMemberValue(TypedDict):
    user_id: str
    role: str


class OrgCallValue(TypedDict):
    organization_id: str
    member: OrgMemberValue


class HttpScope(TypedDict):
    path: str


class AuditCall(TypedDict):
    user_id: str
    action: Literal["created"]
    litellm_changed_by: str | None
    user_api_key_dict: UserAPIKeyAuth
    litellm_proxy_admin_name: str
    before_value: None
    after_value: str


IDENTITY: Final = TypeAdapter(UserIdentity)
ORG: Final = TypeAdapter(OrgCallValue)
SCOPE: Final = TypeAdapter(HttpScope)
KEY_FIELDS: Final = TypeAdapter(dict[str, JsonValue])


class Effects:
    def __init__(self, state: State) -> None:
        self.state = state

    async def permission(
        self, *, data_json: dict[str, JsonValue], prisma_client: PrismaClient
    ) -> dict[str, JsonValue]:
        del prisma_client
        identity = IDENTITY.validate_python(data_json)["user_id"]
        self.state.record(f"prepare:{identity}", "prepare", identity)
        if data_json["object_permission"] is not None:
            data_json["object_permission_id"] = f"permission-{identity}"
            del data_json["object_permission"]
        data_json.update(self.state.input_value["prepare_extra"])
        return data_json

    async def key(self, **fields: JsonValue | tuple[JsonValue, ...]) -> JsonValue:
        identity = IDENTITY.validate_python(fields)["user_id"]
        self.state.keys.append(KEY_FIELDS.validate_json(json.dumps(fields)))
        self.state.active += 1
        self.state.peak = max(self.state.peak, self.state.active)
        try:
            self.state.record(f"key:{identity}", "key", identity)
            await asyncio.sleep(0)
        finally:
            self.state.active -= 1
        response = self.state.input_value["key_response"]
        if response is not None:
            return response
        return {"token": f"sk-{identity}"}

    async def add_org(
        self,
        data: OrganizationMemberAddRequest,
        http_request: Request,
        user_api_key_dict: UserAPIKeyAuth,
    ) -> None:
        fields = ORG.validate_json(data.model_dump_json())
        scope = SCOPE.validate_python(http_request)
        user = fields["member"]["user_id"]
        role = fields["member"]["role"]
        organization = fields["organization_id"]
        if user_api_key_dict.user_id != "caller":
            raise ValueError(user_api_key_dict.user_id)
        self.state.record(
            f"org:{user}:{organization}:{scope['path']}:{role}",
            "organization",
            organization,
        )

    async def create_internal_user_audit_log(self, **fields: Unpack[AuditCall]) -> None:
        user = fields["user_id"]
        self.state.record(
            f"audit:{user}:{fields['action']}:{fields['litellm_changed_by']}", "audit", user
        )

    async def invalidate(
        self, *, user_id: str, team_id: str, user_api_key_cache: UserApiKeyCache
    ) -> None:
        del user_api_key_cache
        self.state.record(f"publish:{user_id}:{team_id}", "publish", user_id)


class Metrics:
    def __init__(self, state: State) -> None:
        self.state = state

    def set_team_members_metric(self, team: LiteLLM_TeamTable) -> None:
        del team
        self.state.events.append("metric")


@dataclass
class MetricsFactory:
    get_instance: Callable[[], Metrics]
