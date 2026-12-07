from collections.abc import Mapping, Sequence
from typing import Final, Literal, TypedDict, cast

from litellm.llms.custom_httpx.http_handler import AsyncHTTPHandler
from litellm.models.verification_token import LiteLLM_VerificationToken
from litellm.proxy import proxy_server
from litellm.proxy._types import LitellmTableNames, UserAPIKeyAuth
from litellm.proxy.auth.password_policy import breached_password_error, is_breach_check_enabled
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_endpoints import password_endpoints, session_endpoints
from litellm.proxy.utils import PrismaClient, ProxyLogging, hash_password
from pydantic import JsonValue, TypeAdapter, ValidationError

ADMIN_NAME: Final = "default_user_id"
READ_REFUSED: Final = "session read"
WRITE_REFUSED: Final = "user write"
ARCHIVE_REFUSED: Final = "archive"
DELETE_REFUSED: Final = "session delete"
CACHE_REFUSED: Final = "cache eviction"

TOKENS_IN: Final = TypeAdapter(dict[str, dict[str, list[str]]])
TOKEN_ONE: Final = TypeAdapter(dict[str, str])
USER_FIELDS: Final = TypeAdapter(dict[str, str])
PASSWORD_TEXT: Final = TypeAdapter(str)

Failure = Literal["read", "write", "archive", "delete", "cache"]


class Caller(TypedDict):
    user_id: str | None


class Step(TypedDict):
    function: Literal["change_password", "revoke", "logout"]
    database: bool
    caller: Caller
    stored_password: str | None
    general_settings: dict[str, JsonValue]
    breached: bool
    failures: list[Failure]


class SessionSeed(TypedDict):
    token: str | None
    user_id: str
    team_id: str


class UserRow:
    def __init__(self, password: str | None) -> None:
        self.password = password


class TokenRow:
    def __init__(self, token: str | None, user_id: str, team_id: str) -> None:
        self.token = token
        self.user_id = user_id
        self.team_id = team_id


def tokens_of(where: dict[str, JsonValue]) -> list[str]:
    try:
        return TOKENS_IN.validate_python(where)["token"]["in"]
    except ValidationError:
        return [TOKEN_ONE.validate_python(where)["token"]]


class FakeUserTable:
    def __init__(self, scenario: "Scenario") -> None:
        self.scenario = scenario

    async def find_first(self, *, where: dict[str, JsonValue]) -> UserRow | None:
        user_id = USER_FIELDS.validate_python(where)["user_id"]
        return self.scenario.users.get(user_id)

    async def update(self, *, where: dict[str, JsonValue], data: dict[str, JsonValue]) -> None:
        user_id = USER_FIELDS.validate_python(where)["user_id"]
        if "write" in self.scenario.failures:
            raise self.scenario.error(WRITE_REFUSED)
        row = self.scenario.users[user_id]
        row.password = PASSWORD_TEXT.validate_python(data["password"])
        self.scenario.recorded.append(f"password-write:{user_id}")


class FakeTokenTable:
    def __init__(self, scenario: "Scenario") -> None:
        self.scenario = scenario

    async def find_many(self, *, where: dict[str, JsonValue]) -> list[TokenRow]:
        if "read" in self.scenario.failures:
            raise self.scenario.error(READ_REFUSED)
        fields = USER_FIELDS.validate_python(where)
        return [
            row
            for row in self.scenario.tokens
            if row.user_id == fields["user_id"] and row.team_id == fields["team_id"]
        ]

    async def find_unique(self, *, where: dict[str, JsonValue]) -> TokenRow | None:
        if "read" in self.scenario.failures:
            raise self.scenario.error(READ_REFUSED)
        token = TOKEN_ONE.validate_python(where)["token"]
        return next((row for row in self.scenario.tokens if row.token == token), None)

    async def delete_many(self, *, where: dict[str, JsonValue]) -> int:
        if "delete" in self.scenario.failures:
            raise self.scenario.error(DELETE_REFUSED)
        tokens = tokens_of(where)
        self.scenario.recorded.append(f"delete:{','.join(tokens)}")
        wanted = set(tokens)
        self.scenario.tokens = [row for row in self.scenario.tokens if row.token not in wanted]
        return 0


class FakeArchive:
    def __init__(self, scenario: "Scenario") -> None:
        self.scenario = scenario

    async def persist(
        self,
        keys: Sequence[LiteLLM_VerificationToken],
        prisma_client: PrismaClient,
        user_api_key_dict: UserAPIKeyAuth,
        litellm_changed_by: str | None = None,
    ) -> None:
        del prisma_client, user_api_key_dict
        if "archive" in self.scenario.failures:
            raise self.scenario.error(ARCHIVE_REFUSED)
        tokens = ["" if key.token is None else key.token for key in keys]
        changed = "" if litellm_changed_by is None else litellm_changed_by
        self.scenario.recorded.append(f"archive:{','.join(tokens)}:{changed}")


class FakeCache:
    def __init__(self, scenario: "Scenario") -> None:
        self.scenario = scenario

    async def delete_cache_key_objects(
        self,
        hashed_tokens: Sequence[str],
        user_api_key_cache: UserApiKeyCache,
        proxy_logging_obj: ProxyLogging | None,
    ) -> None:
        del user_api_key_cache, proxy_logging_obj
        if "cache" in self.scenario.failures:
            raise self.scenario.error(CACHE_REFUSED)
        self.scenario.recorded.append(f"evict:{','.join(hashed_tokens)}")


class FakeAudit:
    def __init__(self, scenario: "Scenario") -> None:
        self.scenario = scenario

    async def create_object_audit_log(  # noqa: PLR0913, PLR0917  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/audit_logs.py#L162-L171
        self,
        object_id: str,
        action: str,
        litellm_changed_by: str | None,
        user_api_key_dict: UserAPIKeyAuth,
        litellm_proxy_admin_name: str | None,
        table_name: LitellmTableNames,
        before_value: str | None = None,
        after_value: str | None = None,
    ) -> None:
        del user_api_key_dict, before_value
        changed = "" if litellm_changed_by is None else litellm_changed_by
        admin = "" if litellm_proxy_admin_name is None else litellm_proxy_admin_name
        after = "" if after_value is None else after_value
        self.scenario.recorded.append(
            f"audit:{object_id}:{action}:{changed}:{admin}:{table_name.value}:{after}"
        )


class FakeBreach:
    def __init__(self, scenario: "Scenario") -> None:
        self.scenario = scenario

    async def validate_not_breached(
        self,
        password: str,
        general_settings: Mapping[str, JsonValue],
        client: AsyncHTTPHandler | None = None,
    ) -> None:
        del password, client
        if not self.scenario.breached:
            return
        if not is_breach_check_enabled(general_settings):
            return
        raise breached_password_error()


class FakeDatabase:
    def __init__(self, scenario: "Scenario") -> None:
        self.litellm_usertable = FakeUserTable(scenario)
        self.litellm_verificationtoken = FakeTokenTable(scenario)


class FakePrismaClient:
    def __init__(self, database: FakeDatabase) -> None:
        self.db = database


class Scenario:
    def __init__(self, error: type[RuntimeError]) -> None:
        self.error = error
        self.recorded: list[str] = []
        self.failures: set[Failure] = set()
        self.breached = False
        self.settings: dict[str, JsonValue] = {}
        self.users: dict[str, UserRow] = {}
        self.tokens: list[TokenRow] = []
        self.archive = FakeArchive(self)
        self.cache = FakeCache(self)
        self.audit = FakeAudit(self)
        self.breach = FakeBreach(self)
        self.client = FakePrismaClient(FakeDatabase(self))

    def seed(self, seeds: list[SessionSeed]) -> None:
        rows = [TokenRow(seed["token"], seed["user_id"], seed["team_id"]) for seed in seeds]
        self.tokens = rows

    def prepare(self, step: Step) -> None:
        self.failures = set(step["failures"])
        self.breached = step["breached"]
        self.settings.clear()
        self.settings.update(step["general_settings"])
        prisma_client = cast(PrismaClient, self.client)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/proxy_server.py#L2609
        proxy_server.prisma_client = prisma_client if step["database"] else None
        user_id = step["caller"]["user_id"]
        if step["function"] == "change_password" and user_id is not None:
            stored = step["stored_password"]
            self.users[user_id] = UserRow(None if stored is None else hash_password(stored))

    @property
    def effects(self) -> list[str]:
        return self.recorded


def install(scenario: Scenario) -> None:
    proxy_server.general_settings = scenario.settings
    proxy_server.litellm_proxy_admin_name = ADMIN_NAME
    password_endpoints.create_object_audit_log = scenario.audit.create_object_audit_log  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/password_endpoints.py#L161-L169
    password_endpoints.validate_password_not_breached = scenario.breach.validate_not_breached  # type: ignore[attr-defined, assignment]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/password_endpoints.py#L142
    session_endpoints._persist_deleted_verification_tokens = scenario.archive.persist  # type: ignore[attr-defined, assignment]  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/session_endpoints.py#L89-L94
    session_endpoints.delete_cache_key_objects = scenario.cache.delete_cache_key_objects  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/session_endpoints.py#L97-L101


def build(sessions: list[SessionSeed], error: type[RuntimeError]) -> Scenario:
    scenario = Scenario(error)
    scenario.seed(sessions)
    install(scenario)
    return scenario
