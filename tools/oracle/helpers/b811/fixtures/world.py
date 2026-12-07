from collections.abc import Mapping
from dataclasses import dataclass, field
from datetime import datetime

from litellm.models.team import LiteLLM_TeamTable
from litellm.proxy._types import LiteLLM_UserTable, LiteLLM_VerificationToken
from pydantic import JsonValue

from .types import MEMBERSHIP, TEAM, TOKEN, USER, AuditRecord, Spec


@dataclass(order=True)
class AuditRow:
    object_id: str
    record: AuditRecord = field(compare=False)


class World:
    def __init__(self, spec: Spec) -> None:
        self.teams: dict[str, LiteLLM_TeamTable] = {}
        for row in spec["teams"]:
            team = TEAM.validate_python(row)
            self.teams[team.team_id] = team
        self.audit_teams: dict[str, LiteLLM_TeamTable] = {}
        for row in spec["audit_teams"]:
            team = TEAM.validate_python(row)
            self.audit_teams[team.team_id] = team
        self.keys: list[LiteLLM_VerificationToken] = []
        for row in spec["keys"]:
            self.keys.append(TOKEN.validate_python(row))
        self.users: list[LiteLLM_UserTable] = []
        for row in spec["users"]:
            self.users.append(USER.validate_python(row))
        self.memberships: list[tuple[str, str]] = []
        for row in spec["memberships"]:
            membership = MEMBERSHIP.validate_python(row)
            self.memberships.append((membership["user_id"], membership["team_id"]))
        self.jwt_cache_keys = list(spec["jwt_cache_keys"])
        self.audit_enabled = spec["audit_enabled"]
        self.litellm_changed_by = spec["litellm_changed_by"]
        self.events: list[str] = []
        self.archives: list[Mapping[str, JsonValue | datetime]] = []
        self.audits: list[AuditRow] = []
        self.key_audits: list[str] = []
        self.key_archives: list[str] = []
        self.deleted: set[str] = set()
        self.jwt_pending = False

    def audit_view(self, team_id: str) -> LiteLLM_TeamTable | None:
        if self.audit_teams:
            return self.audit_teams.get(team_id)
        return self.teams.get(team_id)

    def remove_team_from_users(self, team_id: str) -> None:
        for user in self.users:
            teams = user.teams
            if teams is not None:
                user.teams = [team for team in teams if team != team_id]

    def remove_memberships(self, team_ids: list[str]) -> None:
        self.memberships = [
            membership for membership in self.memberships if membership[1] not in team_ids
        ]

    def remove_teams(self, team_ids: list[str]) -> None:
        for team_id in team_ids:
            self.deleted.add(team_id)
            self.teams.pop(team_id, None)
