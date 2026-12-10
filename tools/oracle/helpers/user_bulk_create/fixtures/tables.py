from collections.abc import Mapping, Sequence
from typing import TypedDict

from litellm.proxy._types import Member
from pydantic import BaseModel, ConfigDict, Field, JsonValue

from user_bulk_create.fixtures.state import State, StoredRow


class Selection(BaseModel):
    chosen: list[str] = Field(alias="in")


class TeamRow(BaseModel):
    model_config = ConfigDict(extra="allow")
    team_id: str
    members_with_roles: list[Member] = Field(default_factory=list)


class UserWhere(TypedDict):
    user_id: str


class TeamsData(TypedDict):
    teams: Sequence[str]


class Users:
    def __init__(self, state: State) -> None:
        self.state = state

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[StoredRow]:
        if "user_email" in where:
            emails = Selection.model_validate(where["user_email"]).chosen
            self.state.record(f"emails:{','.join(emails)}:insensitive", "emails", "")
            return [
                StoredRow.model_validate(row)
                for row in self.state.input_value["stored"]
                if row["user_email"] is not None
                and row["user_email"].lower() in [email.lower() for email in emails]
            ]
        ids = Selection.model_validate(where["user_id"]).chosen
        if self.state.persisted:
            self.state.record(f"audit-read:{','.join(ids)}", "audit_read", "")
            return [self.state.persisted[identity] for identity in ids]
        self.state.record(f"ids:{','.join(ids)}", "ids", "")
        return [
            StoredRow.model_validate(row)
            for row in self.state.input_value["stored"]
            if row["user_id"] in ids
        ]

    async def create_many(self, *, data: Sequence[Mapping[str, JsonValue]]) -> None:
        self.state.record("insert", "insert", "")
        for fields in data:
            row = StoredRow.model_validate(fields)
            self.state.persisted[row.user_id] = row

    async def update(self, *, where: UserWhere, data: TeamsData) -> None:
        identity = where["user_id"]
        self.state.record(f"detach:{identity}:{','.join(data['teams'])}", "detach", identity)
        row = self.state.persisted[identity]
        self.state.persisted[identity] = row.model_copy(update={"teams": data["teams"]})


class UserRepo:
    def __init__(self, state: State) -> None:
        self.state = state
        self.table = Users(state)

    async def count_billable_users(self) -> int:
        self.state.record("count", "count", "")
        return self.state.input_value["billable"]


class Teams:
    def __init__(self, state: State) -> None:
        self.state = state

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[TeamRow]:
        ids = Selection.model_validate(where["team_id"]).chosen
        self.state.record(f"teams:{','.join(ids)}", "teams", "")
        return [
            TeamRow.model_validate(row)
            for row in self.state.input_value["teams"]
            if row["team_id"] in ids
        ]

    async def update(self, *, where: dict[str, str], data: dict[str, str]) -> None:
        identity = where["team_id"]
        self.state.rosters[identity] = data["members_with_roles"]


class Memberships:
    def __init__(self, state: State) -> None:
        self.state = state

    async def create_many(
        self, *, data: Sequence[Mapping[str, JsonValue]], skip_duplicates: bool
    ) -> None:
        del skip_duplicates
        self.state.memberships.extend(data)
