from typing import Final

from fastapi import HTTPException
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter

from .records import (
    BudgetRecord,
    BudgetRow,
    MembershipRow,
    OrgRow,
    PermissionRow,
    Recorder,
    StoredKey,
    TokenRow,
    UserRow,
)

MAP: Final[TypeAdapter[dict[str, JsonValue]]] = TypeAdapter(dict[str, JsonValue])


class BudgetTable:
    def __init__(self, recorder: Recorder) -> None:
        self.recorder = recorder

    async def create(self, *, data: dict[str, JsonValue]) -> BudgetRow:
        if self.recorder.fail == "budget":
            detail: dict[str, str] = {"error": "budget create failed"}
            raise HTTPException(status_code=500, detail=detail)
        record = BudgetRecord.model_validate(data)
        self.recorder.effects.append(
            {
                "kind": "budget_create",
                "fields": {
                    "soft_budget": record.soft_budget,
                    "model_max_budget": MAP.validate_json(record.model_max_budget),
                    "created_by": record.created_by,
                    "updated_by": record.updated_by,
                },
            }
        )
        return BudgetRow(budget_id="budget-created")


class PermissionTable:
    def __init__(self, recorder: Recorder) -> None:
        self.recorder = recorder

    async def create(self, *, data: dict[str, JsonValue]) -> PermissionRow:
        if self.recorder.fail == "permission":
            detail: dict[str, str] = {"error": "permission create failed"}
            raise HTTPException(status_code=500, detail=detail)
        self.recorder.effects.append({"kind": "permission_create", "fields": data})
        return PermissionRow(object_permission_id="permission-created")


class TokenTable:
    def __init__(self, recorder: Recorder) -> None:
        self.recorder = recorder

    async def find_first(self, *, where: dict[str, JsonValue]) -> None:
        self.recorder.effects.append({"kind": "alias_lookup", "fields": where})
        return None

    async def upsert(
        self,
        *,
        where: dict[str, JsonValue],
        data: dict[str, JsonValue],
        include: dict[str, JsonValue],
    ) -> TokenRow:
        del where, include
        if self.recorder.fail == "key":
            detail: dict[str, str] = {"error": "key insert failed"}
            raise HTTPException(status_code=500, detail=detail)
        stored = StoredKey.model_validate(data["create"])
        self.recorder.inserted = {
            "models": stored.models,
            "key_alias": stored.key_alias,
            "user_id": stored.user_id,
            "team_id": stored.team_id,
            "organization_id": stored.organization_id,
            "project_id": stored.project_id,
            "agent_id": stored.agent_id,
            "max_budget": stored.max_budget,
            "budget_id": stored.budget_id,
            "budget_duration": stored.budget_duration,
            "metadata": MAP.validate_json(stored.metadata),
            "tpm_limit": stored.tpm_limit,
            "rpm_limit": stored.rpm_limit,
            "max_parallel_requests": stored.max_parallel_requests,
            "tpd_limit": stored.tpd_limit,
            "allowed_routes": stored.allowed_routes,
            "key_type": stored.key_type,
            "created_by": stored.created_by,
            "updated_by": stored.updated_by,
            "object_permission_id": stored.object_permission_id,
            "spend": stored.spend,
        }
        return TokenRow.model_validate_json('{"token": "hash-oracle-1"}')


class UserTable:
    def __init__(self, recorder: Recorder, memberships: list[str]) -> None:
        self.recorder = recorder
        self.memberships = memberships

    async def find_unique(
        self, *, where: dict[str, JsonValue], include: dict[str, JsonValue]
    ) -> UserRow:
        del include
        self.recorder.effects.append({"kind": "membership_lookup", "fields": where})
        return UserRow(
            organization_memberships=[
                MembershipRow(organization_id=org) for org in self.memberships
            ]
        )


class OrgTable:
    def __init__(self, recorder: Recorder, organization: JsonValue) -> None:
        self.recorder = recorder
        self.organization = organization

    async def find_unique(self, *, where: dict[str, JsonValue]) -> OrgRow | None:
        self.recorder.effects.append({"kind": "org_lookup", "fields": where})
        if self.organization is None:
            return None
        return OrgRow.model_validate(self.organization)


class CaseDb(PrismaWrapper):
    def __init__(
        self, recorder: Recorder, organization: JsonValue, memberships: list[str]
    ) -> None:
        self.litellm_budgettable = BudgetTable(recorder)
        self.litellm_objectpermissiontable = PermissionTable(recorder)
        self.litellm_verificationtoken = TokenTable(recorder)
        self.litellm_usertable = UserTable(recorder, memberships)
        self.litellm_organizationtable = OrgTable(recorder, organization)


class FakePrisma(PrismaClient):
    def __init__(
        self, recorder: Recorder, organization: JsonValue, memberships: list[str]
    ) -> None:
        self.db = CaseDb(recorder, organization, memberships)
