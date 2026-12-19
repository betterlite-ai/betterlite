from collections.abc import Mapping

from litellm.models.budget import LiteLLM_BudgetTable
from litellm.models.user import LiteLLM_UserTable
from pydantic import JsonValue

from .types import (
    BUDGET_MODEL,
    CREATED_AT,
    UPDATED_AT,
    USER_MODEL,
    BudgetWhere,
    Input,
    MembershipRow,
    MembershipSeed,
    MembershipUpdate,
    MembershipWhere,
    MembershipWrite,
    OrganizationRow,
    OrganizationWhere,
    UserWhere,
)


class FakeUserTable:
    def __init__(self, users: list[LiteLLM_UserTable]) -> None:
        self.users = users

    async def find_unique(
        self,
        *,
        where: Mapping[str, JsonValue],
        include: Mapping[str, JsonValue] | None = None,
    ) -> LiteLLM_UserTable | None:
        del include
        filters = UserWhere.model_validate(dict(where))
        for user in self.users:
            if filters.user_id is not None and user.user_id != filters.user_id:
                continue
            if filters.user_email is not None and user.user_email != filters.user_email:
                continue
            return user
        return None


class FakeOrganizationTable:
    def __init__(self, organization_ids: list[str]) -> None:
        self.organization_ids = organization_ids

    async def find_unique(
        self,
        *,
        where: Mapping[str, JsonValue],
        include: Mapping[str, JsonValue] | None = None,
    ) -> OrganizationRow | None:
        del include
        filters = OrganizationWhere.model_validate(dict(where))
        if filters.organization_id in self.organization_ids:
            return OrganizationRow(organization_id=filters.organization_id)
        return None


class FakeBudgetTable:
    def __init__(self, budgets: list[LiteLLM_BudgetTable]) -> None:
        self.budgets = budgets

    def find(self, budget_id: str | None) -> LiteLLM_BudgetTable | None:
        if budget_id is None:
            return None
        for budget in self.budgets:
            if budget.budget_id == budget_id:
                return budget
        return None

    async def create(self, *, data: Mapping[str, JsonValue]) -> LiteLLM_BudgetTable:
        budget = BUDGET_MODEL.validate_python(dict(data))
        if budget.allowed_models is None:
            budget.allowed_models = []
        self.budgets.append(budget)
        return budget

    async def update(
        self,
        *,
        where: Mapping[str, JsonValue],
        data: Mapping[str, JsonValue],
    ) -> LiteLLM_BudgetTable:
        key = BudgetWhere.model_validate(dict(where))
        for index, budget in enumerate(self.budgets):
            if budget.budget_id == key.budget_id:
                merged = {**budget.model_dump(), **dict(data)}
                self.budgets[index] = BUDGET_MODEL.validate_python(merged)
                return self.budgets[index]
        raise ValueError("Record to update not found.")


class FakeMembershipTable:
    def __init__(self, rows: list[MembershipRow], budgets: FakeBudgetTable) -> None:
        self.rows = rows
        self.budgets = budgets

    async def find_unique(
        self,
        *,
        where: Mapping[str, JsonValue],
        include: Mapping[str, JsonValue] | None = None,
    ) -> MembershipRow | None:
        key = MembershipWhere.model_validate(dict(where)).user_id_organization_id
        for row in self.rows:
            if row.user_id == key.user_id and row.organization_id == key.organization_id:
                found = row.model_copy()
                if include is not None:
                    found.litellm_budget_table = self.budgets.find(row.budget_id)
                return found
        return None

    async def create(self, *, data: Mapping[str, JsonValue]) -> MembershipRow:
        write = MembershipWrite.model_validate(dict(data))
        if any(
            row.user_id == write.user_id and row.organization_id == write.organization_id
            for row in self.rows
        ):
            raise ValueError(
                "Unique constraint failed on the fields: (`user_id`,`organization_id`)"
            )
        row = MembershipRow(
            user_id=write.user_id,
            organization_id=write.organization_id,
            user_role=write.user_role,
            created_at=CREATED_AT,
            updated_at=UPDATED_AT,
        )
        self.rows.append(row)
        return row

    async def update(
        self,
        *,
        where: Mapping[str, JsonValue],
        data: Mapping[str, JsonValue],
    ) -> MembershipRow:
        key = MembershipWhere.model_validate(dict(where)).user_id_organization_id
        changes = MembershipUpdate.model_validate(dict(data))
        for row in self.rows:
            if row.user_id == key.user_id and row.organization_id == key.organization_id:
                if changes.user_role is not None:
                    row.user_role = changes.user_role
                if changes.budget_id is not None:
                    row.budget_id = changes.budget_id
                row.updated_at = UPDATED_AT
                return row
        raise ValueError("Record to update not found.")

    async def delete(self, *, where: Mapping[str, JsonValue]) -> MembershipRow:
        key = MembershipWhere.model_validate(dict(where)).user_id_organization_id
        for index, row in enumerate(self.rows):
            if row.user_id == key.user_id and row.organization_id == key.organization_id:
                return self.rows.pop(index)
        raise ValueError("Record to delete does not exist.")


class FakeDb:
    def __init__(self, input_value: Input) -> None:
        seed = input_value["seed"]
        self.litellm_usertable = FakeUserTable(
            [USER_MODEL.validate_python(dict(row)) for row in seed["users"]]
        )
        self.litellm_organizationtable = FakeOrganizationTable(seed["organizations"])
        self.litellm_budgettable = FakeBudgetTable(
            [BUDGET_MODEL.validate_python(dict(row)) for row in seed["budgets"]]
        )
        self.litellm_organizationmembership = FakeMembershipTable(
            [
                MembershipRow(
                    user_id=member.user_id,
                    organization_id=member.organization_id,
                    user_role=member.user_role,
                    spend=member.spend,
                    budget_id=member.budget_id,
                    created_at=CREATED_AT,
                    updated_at=UPDATED_AT,
                )
                for member in (
                    MembershipSeed.model_validate(dict(row)) for row in seed["memberships"]
                )
            ],
            self.litellm_budgettable,
        )


class FakePrisma:
    def __init__(self, input_value: Input) -> None:
        self.db = FakeDb(input_value)

    async def insert_data(
        self,
        data: Mapping[str, JsonValue],
        table_name: str,
    ) -> LiteLLM_UserTable:
        del table_name
        user = USER_MODEL.validate_python(
            {
                **dict(data),
                "teams": [],
                "spend": 0.0,
                "metadata": {},
                "allowed_cache_controls": [],
                "policies": [],
                "model_spend": {},
                "model_max_budget": {},
                "created_at": CREATED_AT,
                "updated_at": UPDATED_AT,
            }
        )
        for existing in self.db.litellm_usertable.users:
            if existing.user_id == user.user_id:
                return existing
        self.db.litellm_usertable.users.append(user)
        return user
