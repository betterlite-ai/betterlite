from collections.abc import Callable
from logging import INFO, Handler, LogRecord, getLogger
from typing import Final, Literal, TypeAlias, TypedDict

from litellm.models.team import LiteLLM_TeamTable, Member
from litellm.proxy._types import TeamMemberAddRequest
from litellm.proxy.management_endpoints import team_endpoints
from litellm.proxy.utils import PrismaClient
from pydantic import TypeAdapter
from typing_extensions import override

# betterlite drops the license gate; pass the licensed value so a non-admin member is unchanged
PREMIUM_USER: Final[bool] = True
MEMBER: Final[TypeAdapter[Member]] = TypeAdapter(Member)
TEAM: Final[TypeAdapter[LiteLLM_TeamTable]] = TypeAdapter(LiteLLM_TeamTable)
# both LiteLLM functions lack a return annotation; the typed aliases keep their calls out of Any
CHECK: Final[
    Callable[[PrismaClient | None, TeamMemberAddRequest, bool], None]
] = team_endpoints.team_call_validation_checks
DUPLICATE: Final[
    Callable[[TeamMemberAddRequest, LiteLLM_TeamTable], None]
] = team_endpoints.team_member_add_duplication_check
EMPTY_MEMBERS: Final[list[Member]] = []


class MemberValue(TypedDict):
    user_id: str | None
    user_email: str | None
    role: Literal["admin", "user"]


class TeamValue(TypedDict):
    team_id: str
    members_with_roles: list[Member]


class CallValidationOne(TypedDict):
    function: Literal["call_validation_one"]
    connected: bool
    team_id: str | None
    member: MemberValue | None


class CallValidationMany(TypedDict):
    function: Literal["call_validation_many"]
    connected: bool
    team_id: str | None
    members: list[MemberValue] | None


class DuplicateCheckOne(TypedDict):
    function: Literal["duplicate_check_one"]
    member: MemberValue
    existing_members: list[MemberValue]


class DuplicateCheckMany(TypedDict):
    function: Literal["duplicate_check_many"]
    members: list[MemberValue]
    existing_members: list[MemberValue]


Input: TypeAlias = CallValidationOne | CallValidationMany | DuplicateCheckOne | DuplicateCheckMany


class ValidationAnswer(TypedDict):
    validated: bool


class DuplicateAnswer(TypedDict):
    logged: bool


Answer: TypeAlias = ValidationAnswer | DuplicateAnswer


class Database(PrismaClient):
    def __init__(self) -> None: ...


class LogCapture(Handler):
    def __init__(self) -> None:
        super().__init__()
        self.messages: list[str] = []

    @override
    def emit(self, record: LogRecord) -> None:
        self.messages.append(record.getMessage())


def request_with_nulls(
    team_id: str | None,
    member: Member | list[Member] | None,
) -> TeamMemberAddRequest:
    request = TeamMemberAddRequest.model_construct(
        team_id="" if team_id is None else team_id,
        member=EMPTY_MEMBERS if member is None else member,
    )
    if team_id is None and member is None:
        return request.model_copy(update={"team_id": None, "member": None})
    if team_id is None:
        return request.model_copy(update={"team_id": None})
    if member is None:
        return request.model_copy(update={"member": None})
    return request


def call_validation(client: PrismaClient | None, request: TeamMemberAddRequest) -> ValidationAnswer:
    CHECK(client, request, PREMIUM_USER)
    return {"validated": True}


def call_validation_one(input_value: CallValidationOne) -> ValidationAnswer:
    member = input_value["member"]
    parsed = None if member is None else MEMBER.validate_python(member)
    request = request_with_nulls(input_value["team_id"], parsed)
    client = Database() if input_value["connected"] else None
    return call_validation(client, request)


def call_validation_many(input_value: CallValidationMany) -> ValidationAnswer:
    members = input_value["members"]
    parsed = None if members is None else [MEMBER.validate_python(entry) for entry in members]
    request = request_with_nulls(input_value["team_id"], parsed)
    client = Database() if input_value["connected"] else None
    return call_validation(client, request)


def duplicate_check_one(call: DuplicateCheckOne) -> DuplicateAnswer:
    data = TeamMemberAddRequest.model_construct(
        team_id="",
        member=MEMBER.validate_python(call["member"]),
    )
    return duplication(data, call["existing_members"])


def duplicate_check_many(call: DuplicateCheckMany) -> DuplicateAnswer:
    data = TeamMemberAddRequest.model_construct(
        team_id="",
        member=[MEMBER.validate_python(entry) for entry in call["members"]],
    )
    return duplication(data, call["existing_members"])


def duplication(data: TeamMemberAddRequest, existing_members: list[MemberValue]) -> DuplicateAnswer:
    values: TeamValue = {
        "team_id": "",
        "members_with_roles": [
            MEMBER.validate_python(entry) for entry in existing_members
        ],
    }
    team = TEAM.validate_python(values)
    capture = LogCapture()
    logger = getLogger("LiteLLM Proxy")
    previous_handlers = list(logger.handlers)
    previous_level = logger.level
    previous_propagate = logger.propagate
    # LiteLLM's shared handler writes INFO to stdout, which would break the helper's JSON protocol
    logger.handlers = [capture]
    logger.propagate = False
    logger.setLevel(INFO)
    try:
        DUPLICATE(data, team)
    finally:
        logger.handlers = previous_handlers
        logger.propagate = previous_propagate
        logger.setLevel(previous_level)
    return {"logged": bool(capture.messages)}


def run(input_value: Input) -> Answer:
    match input_value["function"]:
        case "call_validation_one":
            return call_validation_one(input_value)
        case "call_validation_many":
            return call_validation_many(input_value)
        case "duplicate_check_one":
            return duplicate_check_one(input_value)
        case "duplicate_check_many":
            return duplicate_check_many(input_value)
