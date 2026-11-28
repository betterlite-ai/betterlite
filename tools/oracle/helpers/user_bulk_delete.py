import asyncio
from collections.abc import Collection
from importlib import import_module
from pathlib import Path
from typing import Final, Literal, Protocol, TypedDict, cast

from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth
from litellm.proxy.common_utils.user_api_key_cache import UserApiKeyCache
from litellm.proxy.list_api.common import ManagementProblem
from litellm.proxy.management_helpers import bulk_user_deletion
from litellm.proxy.utils import PrismaClient
from litellm.types.proxy.management_endpoints.internal_user_endpoints import (
    BulkDeleteUserRequest,
    UserDeleteResult,
)
from pydantic import JsonValue, TypeAdapter

Failure = Literal["archive", "user_delete", "cache_delete", "broadcast", "key_audit"]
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


class ResultValue(TypedDict):
    user_id: str
    user_email: str | None
    success: bool
    teams_removed: list[str]
    error: str | None


class ProblemValue(TypedDict):
    status: int
    type: str
    detail: str


class ProblemOutcome(TypedDict):
    problem: ProblemValue


class FailureOutcome(TypedDict):
    failure: str
    effects: list[str]


class ResultsOutcome(TypedDict):
    results: list[ResultValue]
    effects: list[str]


class Tables(Protocol):
    def build(
        self, seed: dict[str, JsonValue], effects: list[str], failures: Collection[str]
    ) -> PrismaClient: ...


class Fixtures(Protocol):
    def install(
        self,
        effects: list[str],
        failures: Collection[str],
        fail_user: str | None,
        error: type[RuntimeError],
    ) -> None: ...


__path__ = [str(Path(__file__).with_suffix(""))]

TABLES: Final[Tables] = cast(Tables, import_module("user_bulk_delete.fixtures.tables"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_deletion.py#L422
HOOKS: Final[Fixtures] = cast(Fixtures, import_module("user_bulk_delete.fixtures"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_helpers/bulk_user_deletion.py#L482


class InjectedStepError(RuntimeError):
    pass


def caller_auth(caller: CallerFields) -> UserAPIKeyAuth:
    user_id = caller["user_id"]
    role = caller["user_role"]
    if role is None:
        return UserAPIKeyAuth(user_id=user_id)
    return UserAPIKeyAuth(user_id=user_id, user_role=LitellmUserRoles(role))


def result_value(result: UserDeleteResult) -> ResultValue:
    return {
        "user_id": result.user_id,
        "user_email": result.user_email,
        "success": result.success,
        "teams_removed": list(result.teams_removed),
        "error": result.error,
    }


def problem_value(problem: ManagementProblem) -> ProblemValue:
    detail = problem.problem
    return {"status": detail.status, "type": detail.type, "detail": detail.detail}


def run(input_value: Input) -> JsonValue:
    effects: list[str] = []
    failures = set(input_value["failures"])
    database = TABLES.build(input_value["database"], effects, failures)
    HOOKS.install(effects, failures, input_value["fail_user"], InjectedStepError)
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
        problem_outcome: ProblemOutcome = {"problem": problem_value(problem)}
        return JSON.validate_python(problem_outcome)
    except InjectedStepError as error:
        failure_outcome: FailureOutcome = {"failure": str(error), "effects": effects}
        return JSON.validate_python(failure_outcome)
    results_outcome: ResultsOutcome = {
        "results": [result_value(result) for result in results],
        "effects": effects,
    }
    return JSON.validate_python(results_outcome)
