import asyncio
from collections.abc import Collection, Sequence
from importlib import import_module
from pathlib import Path
from typing import Final, Literal, NotRequired, Protocol, TypedDict, Unpack, cast

from litellm.models.verification_token import LiteLLM_VerificationToken
from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.list_api.common import ManagementProblem
from litellm.proxy.management_helpers import bulk_user_deletion
from litellm.proxy.utils import PrismaClient, ProxyLogging
from litellm.types.proxy.management_endpoints.internal_user_endpoints import (
    BulkDeleteUserRequest,
    UserDeleteResult,
)
from pydantic import JsonValue, TypeAdapter

Failure = Literal["archive", "user_delete", "cache_delete", "broadcast", "key_audit"]
# the text the Rust fixture reports for the same injected failure point
MISSING_ROW: Final = "the stored row selected by the bulk delete is missing"
INVALIDATION_REFUSED: Final = "the auth invalidation cache refused the change"
AUDIT_REFUSED: Final = "the user audit sink refused the record"
JSON: Final = TypeAdapter(JsonValue)


class CallerFields(TypedDict):
    user_id: str | None
    user_role: str | None


class Input(TypedDict):
    caller: CallerFields
    user_ids: list[str]
    database: dict[str, JsonValue]
    failures: list[Failure]
    fail_user: str | None
    changed_by: str | None
    admin_name: str | None


class AuditCall(TypedDict):
    user_id: str
    action: Literal["deleted"]
    litellm_changed_by: str | None
    user_api_key_dict: UserAPIKeyAuth
    litellm_proxy_admin_name: str | None
    before_value: str
    after_value: NotRequired[str | None]


class Tables(Protocol):
    def build(
        self, seed: dict[str, JsonValue], effects: list[str], failures: Collection[str]
    ) -> PrismaClient: ...


__path__ = [str(Path(__file__).with_suffix(""))]

TABLES: Final[Tables] = cast(Tables, import_module("user_bulk_delete.tables"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_deletion.py#L422


class InjectedStepError(RuntimeError):
    pass


class FakeInvalidation:
    def __init__(self, effects: list[str], failures: Collection[str]) -> None:
        self.effects = effects
        self.failures = failures

    async def delete_cache_key_objects(
        self,
        hashed_tokens: Sequence[str],
        user_api_key_cache: UserApiKeyCache,
        proxy_logging_obj: ProxyLogging | None,
    ) -> None:
        del user_api_key_cache, proxy_logging_obj
        if "cache_delete" in self.failures:
            raise InjectedStepError(INVALIDATION_REFUSED)
        for token in hashed_tokens:
            self.effects.append(f"cache-delete:{token}")

    async def evict_and_broadcast(
        self, cache_keys: Sequence[str], user_api_key_cache: UserApiKeyCache
    ) -> None:
        del user_api_key_cache
        if "broadcast" in self.failures:
            raise InjectedStepError(INVALIDATION_REFUSED)
        for key in cache_keys:
            self.effects.append(f"broadcast:{key}")


class FakeKeyHooks:
    def __init__(self, effects: list[str], failures: Collection[str]) -> None:
        self.effects = effects
        self.failures = failures

    def create_key_deleted_audit_logs(
        self,
        keys_being_deleted: Sequence[LiteLLM_VerificationToken],
        user_api_key_dict: UserAPIKeyAuth,
        litellm_changed_by: str | None = None,
    ) -> None:
        del user_api_key_dict
        if "key_audit" in self.failures:
            raise InjectedStepError(MISSING_ROW)
        changed_by = "" if litellm_changed_by is None else litellm_changed_by
        for key in keys_being_deleted:
            token = "" if key.token is None else key.token
            self.effects.append(f"key-audit:{token}:{changed_by}")


class FakeUserHooks:
    def __init__(self, effects: list[str], fail_user: str | None) -> None:
        self.effects = effects
        self.fail_user = fail_user

    async def create_internal_user_audit_log(self, **fields: Unpack[AuditCall]) -> None:
        user_id = fields["user_id"]
        action = fields["action"]
        changed = "" if fields["litellm_changed_by"] is None else fields["litellm_changed_by"]
        admin_field = fields["litellm_proxy_admin_name"]
        admin = "" if admin_field is None else admin_field
        self.effects.append(f"user-audit:{user_id}:{action}:{changed}:{admin}")
        await asyncio.sleep(0)
        if user_id == self.fail_user:
            raise InjectedStepError(AUDIT_REFUSED)


def caller_auth(caller: CallerFields) -> UserAPIKeyAuth:
    user_id = caller["user_id"]
    role = caller["user_role"]
    if role is None:
        return UserAPIKeyAuth(user_id=user_id)
    return UserAPIKeyAuth(user_id=user_id, user_role=LitellmUserRoles(role))


def result_value(result: UserDeleteResult) -> JsonValue:
    return JSON.validate_python(
        {
            "user_id": result.user_id,
            "user_email": result.user_email,
            "success": result.success,
            "teams_removed": list(result.teams_removed),
            "error": result.error,
        }
    )


def problem_value(problem: ManagementProblem) -> JsonValue:
    detail = problem.problem
    return JSON.validate_python(
        {"status": detail.status, "type": detail.type, "detail": detail.detail}
    )


def run(input_value: Input) -> JsonValue:
    effects: list[str] = []
    failures = set(input_value["failures"])
    database = TABLES.build(input_value["database"], effects, failures)
    invalidation = FakeInvalidation(effects, failures)
    bulk_user_deletion.delete_cache_key_objects = invalidation.delete_cache_key_objects  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L3084
    bulk_user_deletion.evict_and_broadcast = invalidation.evict_and_broadcast  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/auth_cache_invalidation_pubsub.py#L126
    # the post-commit sinks LiteLLM reaches through two imported class names
    bulk_user_deletion.KeyManagementEventHooks = FakeKeyHooks(effects, failures)  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_deletion.py#L482
    bulk_user_deletion.UserManagementEventHooks = FakeUserHooks(effects, input_value["fail_user"])  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_deletion.py#L497
    request = BulkDeleteUserRequest(user_ids=tuple(input_value["user_ids"]))
    try:
        results = asyncio.run(
            bulk_user_deletion.bulk_delete_users(
                data=request,
                user_api_key_dict=caller_auth(input_value["caller"]),
                prisma_client=database,
                user_api_key_cache=UserApiKeyCache(),
                proxy_logging_obj=None,
                litellm_proxy_admin_name=input_value["admin_name"],
                litellm_changed_by=input_value["changed_by"],
            )
        )
    except ManagementProblem as problem:
        return JSON.validate_python({"problem": problem_value(problem)})
    except InjectedStepError as error:
        return JSON.validate_python({"failure": str(error), "effects": effects})
    return JSON.validate_python(
        {"results": [result_value(result) for result in results], "effects": effects}
    )
