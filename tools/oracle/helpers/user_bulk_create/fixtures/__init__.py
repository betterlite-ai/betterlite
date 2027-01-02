import asyncio
import logging
from collections.abc import Callable
from functools import partial
from typing import Final, cast

from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.auth.litellm_license import LicenseCheck
from litellm.proxy.common_utils import timezone_utils
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.management.teams.access import TeamAccess
from litellm.proxy.management_helpers import bulk_user_creation
from litellm.types.proxy.management_endpoints.internal_user_endpoints import (
    BulkNewUserItem,
)
from pydantic import JsonValue, TypeAdapter

from user_bulk_create import Input

from .database import Database, NoOrgRoles, Repositories, TeamRepo
from .effects import Effects, Metrics, MetricsFactory
from .state import FrozenDateTime, State, Warnings
from .tables import UserRepo

JSON: Final = TypeAdapter(JsonValue)
USERS: Final = TypeAdapter(list[BulkNewUserItem])


class Unlicensed(LicenseCheck):
    def __init__(self) -> None:
        # Avoid the unrelated filesystem/HTTP setup; use the real MIT seat check.
        self.airgapped_license_data = None


class CreationHooks:
    UserRepository: Callable[[Database], UserRepo]
    TeamRepository: Callable[[Database], TeamRepo]
    UserManagementEventHooks: Effects
    PrometheusLogger: MetricsFactory

    def bind(self, effects: Effects) -> None:
        self._set_object_permission = effects.permission
        self.invalidate_team_member_spend_state = effects.invalidate


def install(state: State) -> Effects:
    repositories = Repositories(state)
    effects = Effects(state)
    timezone_utils.datetime = FrozenDateTime  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/common_utils/timezone_utils.py#L68
    hooks = cast(CreationHooks, bulk_user_creation)  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L31-L60
    hooks.UserRepository = repositories.user_repository
    hooks.TeamRepository = repositories.team_repository
    bulk_user_creation.get_team_access = partial(TeamAccess, NoOrgRoles())  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L291
    CreationHooks.bind(hooks, effects)
    bulk_user_creation.organization_member_add = effects.add_org  # type: ignore[attr-defined]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_creation.py#L682
    hooks.UserManagementEventHooks = effects
    hooks.PrometheusLogger = MetricsFactory(partial(Metrics, state))
    return effects


async def execute(state: State) -> JsonValue:
    effects = install(state)
    role = state.input_value["caller_role"]
    auth = UserAPIKeyAuth(
        user_id="caller", user_role=None if role is None else LitellmUserRoles(role)
    )
    database = Database(state)
    response = await bulk_user_creation.bulk_create_users(
        users=USERS.validate_python(state.input_value["users"]),
        user_api_key_dict=auth,
        prisma_client=database,
        license_check=Unlicensed(),
        litellm_proxy_admin_name="proxy-admin",
        user_api_key_cache=UserApiKeyCache(),
        generate_key=effects.key,
    )
    return JSON.validate_json(response.model_dump_json())


def run(fields: Input) -> JsonValue:
    state = State(fields)
    warnings = Warnings(state)
    logger = logging.getLogger("LiteLLM Proxy")
    logger.addHandler(warnings)
    response: JsonValue = None
    failure: str | None = None
    try:
        response = asyncio.run(execute(state))
    except RuntimeError as error:
        failure = str(error)
    finally:
        logger.removeHandler(warnings)
    result = {
        "response": response,
        "failure": failure,
        "events": state.events,
        "key_fields": state.keys,
        "persisted": sorted(state.persisted),
        "warnings": state.warnings,
        "peak_keys": state.peak,
    }
    return JSON.validate_python(result)
