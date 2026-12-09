from typing import Final, Literal, TypeAlias, TypedDict

import litellm
from pydantic import JsonValue, TypeAdapter

litellm.suppress_debug_info = True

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


class TagQuery(TypedDict):
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    tags: str | None
    timezone: int | None


class OrganizationQuery(TypedDict):
    organization_ids: str | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    exclude_organization_ids: str | None
    timezone: int | None


class CustomerQuery(TypedDict):
    end_user_ids: str | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    exclude_end_user_ids: str | None
    timezone: int | None


class AgentQuery(TypedDict):
    agent_ids: str | None
    start_date: str | None
    end_date: str | None
    model: str | None
    api_key: str | None
    exclude_agent_ids: str | None
    timezone: int | None


class ParseUserCall(TypedDict):
    function: Literal["parse_user"]
    query: UserQuery


class ParseTeamCall(TypedDict):
    function: Literal["parse_team"]
    query: TeamQuery


class ParseTagCall(TypedDict):
    function: Literal["parse_tag"]
    query: TagQuery


class ParseOrganizationCall(TypedDict):
    function: Literal["parse_organization"]
    query: OrganizationQuery


class ParseCustomerCall(TypedDict):
    function: Literal["parse_customer"]
    query: CustomerQuery


class ParseAgentCall(TypedDict):
    function: Literal["parse_agent"]
    query: AgentQuery


class DispatchTagCall(TypedDict):
    function: Literal["dispatch_tag"]
    caller: Caller
    query: TagQuery


class DispatchCustomerCall(TypedDict):
    function: Literal["dispatch_customer"]
    caller: Caller
    query: CustomerQuery


class ResolversCall(TypedDict):
    function: Literal["resolvers"]


Input: TypeAlias = (
    ParseUserCall
    | ParseTeamCall
    | ParseTagCall
    | ParseOrganizationCall
    | ParseCustomerCall
    | ParseAgentCall
    | DispatchTagCall
    | DispatchCustomerCall
    | ResolversCall
)
