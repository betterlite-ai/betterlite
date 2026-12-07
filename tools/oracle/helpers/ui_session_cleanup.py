import asyncio
import importlib
import sys
from datetime import datetime, timezone, tzinfo
from types import ModuleType
from typing import Final, Literal, TypeAlias, TypedDict

from litellm.models.verification_token import LiteLLM_VerificationToken
from litellm.proxy._types import KeyRequest, UserAPIKeyAuth
from litellm.proxy.common_utils import expired_ui_session_key_cleanup_manager as cleanup_module
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.db.prisma_client import PrismaWrapper
from litellm.proxy.utils import PrismaClient
from pydantic import JsonValue, TypeAdapter

DATETIME_MODULE: Final = "datetime"
ENDPOINTS_MODULE: Final = "litellm.proxy.management_endpoints.key_management_endpoints"
HOOKS_MODULE: Final = "litellm.proxy.hooks.key_management_event_hooks"

LockName: TypeAlias = Literal[
    "absent", "no_cache", "denied_false", "denied_null", "acquired", "release_fails"
]
DeleteFailureName: TypeAlias = Literal["none", "raced", "failed"]
HookFailureName: TypeAlias = Literal["none", "failed"]


class RowInput(TypedDict):
    token: str | None


class DeleteInput(TypedDict):
    response: dict[str, JsonValue] | None
    rows: list[RowInput]
    failure: DeleteFailureName


class HookInput(TypedDict):
    failure: HookFailureName


class CallInput(TypedDict):
    now: datetime
    batch_size: int
    rows: list[RowInput]
    lock: LockName
    delete: DeleteInput
    hook: HookInput


class Input(TypedDict):
    calls: list[JsonValue]


class QueryWhereExpires(TypedDict):
    lt: datetime


class QueryWhere(TypedDict):
    team_id: str
    expires: QueryWhereExpires


class QueryState(TypedDict):
    team_id: str
    before: str
    take: int


class CallerView(TypedDict):
    user_id: str | None
    user_role: str | None
    api_key: str | None
    token: str | None


class DeleteState(TypedDict):
    tokens: list[str]
    user_id: str | None
    user_role: str | None
    api_key: str | None
    token: str | None
    changed_by: str | None


class HookState(TypedDict):
    keys: list[str] | None
    rows: list[str | None]
    response: dict[str, JsonValue]
    user_id: str | None
    user_role: str | None
    api_key: str | None
    token: str | None
    changed_by: str | None


CALL: Final = TypeAdapter(CallInput)
CALLER: Final = TypeAdapter(CallerView)
JSON: Final = TypeAdapter(JsonValue)


class MissingSessionKeysError(RuntimeError):
    status_code: int = 404


class DeleteFailureError(RuntimeError):
    pass


class HookFailureError(RuntimeError):
    pass


class LockReleaseFailureError(RuntimeError):
    pass


class FixedClock:
    moment: datetime

    def __init__(self, moment: datetime) -> None:
        self.moment = moment

    def now(self, tz: tzinfo | None = None) -> datetime:
        del tz
        return self.moment


class FakeDatetimeModule(ModuleType):
    datetime: FixedClock
    timezone: type[tzinfo]

    def __init__(self, clock: FixedClock) -> None:
        super().__init__(DATETIME_MODULE)
        self.datetime = clock
        self.timezone = timezone


class FakeTokenRow:
    token: str | None

    def __init__(self, row: RowInput) -> None:
        self.token = row.get("token")


class FakeTokenTable:
    def __init__(
        self, rows: list[RowInput], journal: list[str], queries: list[QueryState]
    ) -> None:
        self.rows = rows
        self.journal = journal
        self.queries = queries

    async def find_many(self, *, where: QueryWhere, take: int) -> list[FakeTokenRow]:
        self.journal.append("query")
        self.queries.append(
            QueryState(
                team_id=where["team_id"],
                before=where["expires"]["lt"].isoformat(),
                take=take,
            )
        )
        return [FakeTokenRow(row) for row in self.rows]


class FakeDatabase(PrismaWrapper):
    def __init__(self, tokens: FakeTokenTable) -> None:
        self.litellm_verificationtoken = tokens


class FakePrismaClient(PrismaClient):
    def __init__(self, database: FakeDatabase) -> None:
        self.db = database


class LockSpy:
    def __init__(self, mode: LockName, journal: list[str]) -> None:
        self.mode = mode
        self.journal = journal
        self.redis_cache = mode != "no_cache"

    async def acquire_lock(self, *, cronjob_id: str) -> bool | None:
        self.journal.append(f"acquire:{cronjob_id}")
        if self.mode == "denied_false":
            return False
        if self.mode == "denied_null":
            return None
        return True

    async def release_lock(self, *, cronjob_id: str) -> None:
        self.journal.append(f"release:{cronjob_id}")
        if self.mode == "release_fails":
            raise LockReleaseFailureError("the cleanup job lock could not be released")


def caller_view(user: UserAPIKeyAuth) -> CallerView:
    return CALLER.validate_json(user.model_dump_json())


class DeleteSpy:
    def __init__(
        self, fixture: DeleteInput, journal: list[str], calls: list[DeleteState]
    ) -> None:
        self.fixture = fixture
        self.journal = journal
        self.calls = calls

    async def __call__(
        self,
        tokens: list[str],
        user_api_key_cache: UserApiKeyCache,
        user_api_key_dict: UserAPIKeyAuth,
        litellm_changed_by: str | None = None,
    ) -> tuple[JsonValue, list[LiteLLM_VerificationToken]]:
        del user_api_key_cache
        caller = caller_view(user_api_key_dict)
        self.journal.append("delete")
        self.calls.append(
            DeleteState(
                tokens=list(tokens),
                user_id=caller["user_id"],
                user_role=caller["user_role"],
                api_key=caller["api_key"],
                token=caller["token"],
                changed_by=litellm_changed_by,
            )
        )
        failure = self.fixture["failure"]
        if failure == "raced":
            raise MissingSessionKeysError("the selected keys were already deleted")
        if failure == "failed":
            raise DeleteFailureError("the deletion failed")
        rows = [LiteLLM_VerificationToken(token=row.get("token")) for row in self.fixture["rows"]]
        return self.fixture["response"], rows


class HookSpy:
    def __init__(self, fixture: HookInput, journal: list[str], calls: list[HookState]) -> None:
        self.fixture = fixture
        self.journal = journal
        self.calls = calls

    async def async_key_deleted_hook(
        self,
        data: KeyRequest,
        keys_being_deleted: list[LiteLLM_VerificationToken],
        response: dict[str, JsonValue],
        user_api_key_dict: UserAPIKeyAuth,
        litellm_changed_by: str | None = None,
    ) -> None:
        caller = caller_view(user_api_key_dict)
        self.journal.append("hook")
        self.calls.append(
            HookState(
                keys=data.keys,
                rows=[row.token for row in keys_being_deleted],
                response=response,
                user_id=caller["user_id"],
                user_role=caller["user_role"],
                api_key=caller["api_key"],
                token=caller["token"],
                changed_by=litellm_changed_by,
            )
        )
        if self.fixture["failure"] == "failed":
            raise HookFailureError("the deleted key hook failed")


class FakeEndpointsModule(ModuleType):
    delete_verification_tokens: DeleteSpy

    def __init__(self, delete: DeleteSpy) -> None:
        super().__init__(ENDPOINTS_MODULE)
        self.delete_verification_tokens = delete


class FakeHooksModule(ModuleType):
    KeyManagementEventHooks: HookSpy

    def __init__(self, hooks: HookSpy) -> None:
        super().__init__(HOOKS_MODULE)
        self.KeyManagementEventHooks = hooks


def lock_for(mode: LockName, journal: list[str]) -> LockSpy | None:
    if mode == "absent":
        return None
    return LockSpy(mode, journal)


def install_fakes(
    delete: DeleteSpy, hooks: HookSpy, clock: FixedClock
) -> tuple[ModuleType, ModuleType, ModuleType]:
    saved = (
        sys.modules[DATETIME_MODULE],
        sys.modules[ENDPOINTS_MODULE],
        sys.modules[HOOKS_MODULE],
    )
    sys.modules[DATETIME_MODULE] = FakeDatetimeModule(clock)
    sys.modules[ENDPOINTS_MODULE] = FakeEndpointsModule(delete)
    sys.modules[HOOKS_MODULE] = FakeHooksModule(hooks)
    return saved


def restore_fakes(saved: tuple[ModuleType, ModuleType, ModuleType]) -> None:
    sys.modules[DATETIME_MODULE] = saved[0]
    sys.modules[ENDPOINTS_MODULE] = saved[1]
    sys.modules[HOOKS_MODULE] = saved[2]


def bind_fakes(delete: DeleteSpy, hooks: HookSpy, clock: FixedClock) -> None:
    saved = install_fakes(delete, hooks, clock)
    try:
        importlib.reload(cleanup_module)
    finally:
        restore_fakes(saved)


def cleanup_call(call: CallInput) -> JsonValue:
    journal: list[str] = []
    queries: list[QueryState] = []
    deletions: list[DeleteState] = []
    hooks: list[HookState] = []
    table = FakeTokenTable(call["rows"], journal, queries)
    delete = DeleteSpy(call["delete"], journal, deletions)
    hook = HookSpy(call["hook"], journal, hooks)
    lock = lock_for(call["lock"], journal)
    bind_fakes(delete, hook, FixedClock(call["now"]))
    manager = cleanup_module.ExpiredUISessionKeyCleanupManager(
        prisma_client=FakePrismaClient(FakeDatabase(table)),
        user_api_key_cache=UserApiKeyCache(),
        pod_lock_manager=lock,
    )
    count: int | None = None
    release_failed = False
    try:
        returned = asyncio.run(manager.cleanup_expired_keys())
        count = int(returned)
    except LockReleaseFailureError:
        release_failed = True
    state = {
        "count": count,
        "release_failed": release_failed,
        "journal": journal,
        "queries": queries,
        "deletions": deletions,
        "hooks": hooks,
    }
    return JSON.validate_python(state)


def run(input_value: Input) -> JsonValue:
    answers: list[JsonValue] = [
        cleanup_call(CALL.validate_python(call)) for call in input_value["calls"]
    ]
    return {"calls": answers}
