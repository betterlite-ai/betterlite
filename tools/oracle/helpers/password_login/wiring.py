from collections.abc import Iterator
from contextlib import contextmanager

from litellm.proxy import proxy_server
from litellm.proxy._types import UpdateUserRequest, UserAPIKeyAuth
from litellm.proxy.auth import login_utils
from litellm.proxy.auth.auth_checks import ExperimentalUIJWTToken
from pydantic import TypeAdapter
from typing_extensions import TypedDict

from b10118 import FixedClock
from password_login.effects import Client, Effects, Repository


class Mutation(TypedDict):
    user_id: str
    user_role: str


class Mutations:
    def __init__(self, effects: Effects) -> None:
        self.effects = effects
        self.authority = "proxy_admin"

    async def update(
        self, data: UpdateUserRequest, user_api_key_dict: UserAPIKeyAuth,
    ) -> None:
        del user_api_key_dict
        mutation = TypeAdapter(Mutation).validate_json(data.model_dump_json())
        if mutation["user_role"] != self.authority:
            raise ValueError("unexpected administrator role")
        self.effects.events.append({"effect": "admin", "user_id": mutation["user_id"]})
        self.effects.fail("admin")


@contextmanager
def collaborators(effects: Effects) -> Iterator[None]:
    old_repository = login_utils.UserRepository  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L46
    login_utils.UserRepository = Repository  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L46
    old_datetime = login_utils.datetime  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L11
    login_utils.datetime = FixedClock  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L11
    old_user_update = login_utils.user_update  # type: ignore[attr-defined, misc]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L37
    login_utils.user_update = Mutations(effects).update  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L37
    old_generate = login_utils.generate_key_helper_fn  # type: ignore[attr-defined, misc]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L38
    login_utils.generate_key_helper_fn = effects.generate  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L38
    old_screen = login_utils.is_password_breached  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L36
    login_utils.is_password_breached = effects.screen  # type: ignore[attr-defined, assignment]  # pyright: ignore[reportPrivateImportUsage, reportAssignmentType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L36
    old_client = proxy_server.prisma_client
    proxy_server.prisma_client = Client(effects) if effects.value["global_db"] else None
    old_duration = login_utils.LITELLM_UI_SESSION_DURATION  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L20
    duration = effects.value["env"].get("LITELLM_UI_SESSION_DURATION")
    login_utils.LITELLM_UI_SESSION_DURATION = "24h" if duration is None else duration  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L20
    old_experimental = ExperimentalUIJWTToken.get_experimental_ui_login_jwt_auth_token
    ExperimentalUIJWTToken.get_experimental_ui_login_jwt_auth_token = effects.experimental  # type: ignore[method-assign]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L365-L388
    try:
        yield
    finally:
        login_utils.UserRepository = old_repository  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L46
        login_utils.datetime = old_datetime  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L11
        login_utils.user_update = old_user_update  # type: ignore[attr-defined, misc]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L37
        login_utils.generate_key_helper_fn = old_generate  # type: ignore[attr-defined, misc]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L38
        login_utils.is_password_breached = old_screen  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage, reportUnknownVariableType, reportAny]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L36
        proxy_server.prisma_client = old_client
        login_utils.LITELLM_UI_SESSION_DURATION = old_duration  # type: ignore[attr-defined]  # pyright: ignore[reportPrivateImportUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L20
        ExperimentalUIJWTToken.get_experimental_ui_login_jwt_auth_token = old_experimental  # type: ignore[method-assign]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/login_utils.py#L365-L388
