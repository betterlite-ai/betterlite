import asyncio
from collections.abc import Collection, Sequence
from typing import Final, Literal, NotRequired, TypedDict, Unpack

from litellm.models.verification_token import LiteLLM_VerificationToken
from litellm.proxy._types import UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management_helpers import bulk_user_deletion
from litellm.proxy.utils import ProxyLogging

MISSING_ROW: Final = "the stored row selected by the bulk delete is missing"
INVALIDATION_REFUSED: Final = "the auth invalidation cache refused the change"
AUDIT_REFUSED: Final = "the user audit sink refused the record"


class AuditCall(TypedDict):
    user_id: str
    action: Literal["deleted"]
    litellm_changed_by: str | None
    user_api_key_dict: UserAPIKeyAuth
    litellm_proxy_admin_name: str | None
    before_value: str
    after_value: NotRequired[str | None]


class FakeInvalidation:
    def __init__(
        self, effects: list[str], failures: Collection[str], error: type[RuntimeError]
    ) -> None:
        self.effects = effects
        self.failures = failures
        self.error = error

    async def delete_cache_key_objects(
        self,
        hashed_tokens: Sequence[str],
        user_api_key_cache: UserApiKeyCache,
        proxy_logging_obj: ProxyLogging | None,
    ) -> None:
        del user_api_key_cache, proxy_logging_obj
        if "cache_delete" in self.failures:
            raise self.error(INVALIDATION_REFUSED)
        for token in hashed_tokens:
            self.effects.append(f"cache-delete:{token}")

    async def evict_and_broadcast(
        self, cache_keys: Sequence[str], user_api_key_cache: UserApiKeyCache
    ) -> None:
        del user_api_key_cache
        if "broadcast" in self.failures:
            raise self.error(INVALIDATION_REFUSED)
        for key in cache_keys:
            self.effects.append(f"broadcast:{key}")


class FakeKeyHooks:
    def __init__(
        self, effects: list[str], failures: Collection[str], error: type[RuntimeError]
    ) -> None:
        self.effects = effects
        self.failures = failures
        self.error = error

    def create_key_deleted_audit_logs(
        self,
        keys_being_deleted: Sequence[LiteLLM_VerificationToken],
        user_api_key_dict: UserAPIKeyAuth,
        litellm_changed_by: str | None = None,
    ) -> None:
        del user_api_key_dict
        if "key_audit" in self.failures:
            raise self.error(MISSING_ROW)
        changed_by = "" if litellm_changed_by is None else litellm_changed_by
        for key in keys_being_deleted:
            token = "" if key.token is None else key.token
            self.effects.append(f"key-audit:{token}:{changed_by}")


class FakeUserHooks:
    def __init__(
        self, effects: list[str], fail_user: str | None, error: type[RuntimeError]
    ) -> None:
        self.effects = effects
        self.fail_user = fail_user
        self.error = error

    async def create_internal_user_audit_log(self, **fields: Unpack[AuditCall]) -> None:
        user_id = fields["user_id"]
        action = fields["action"]
        changed = "" if fields["litellm_changed_by"] is None else fields["litellm_changed_by"]
        admin_field = fields["litellm_proxy_admin_name"]
        admin = "" if admin_field is None else admin_field
        self.effects.append(f"user-audit:{user_id}:{action}:{changed}:{admin}")
        await asyncio.sleep(0)
        if user_id == self.fail_user:
            raise self.error(AUDIT_REFUSED)


def install(
    effects: list[str],
    failures: Collection[str],
    fail_user: str | None,
    error: type[RuntimeError],
) -> None:
    invalidation = FakeInvalidation(effects, failures, error)
    bulk_user_deletion.delete_cache_key_objects = invalidation.delete_cache_key_objects  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_checks.py#L3084
    bulk_user_deletion.evict_and_broadcast = invalidation.evict_and_broadcast  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/auth_cache_invalidation_pubsub.py#L126
    bulk_user_deletion.KeyManagementEventHooks = FakeKeyHooks(effects, failures, error)  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_deletion.py#L482
    bulk_user_deletion.UserManagementEventHooks = FakeUserHooks(effects, fail_user, error)  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_deletion.py#L497
