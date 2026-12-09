from typing import TypedDict

from fastapi import HTTPException
from litellm.proxy._types import ProxyException
from litellm.proxy.management_endpoints.scim.scim_v2 import (
    RosterWriteFailure,
    SCIMRosterSyncError,
    _roster_write_status,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/scim/scim_v2.py#L2213
)


class Failure(TypedDict):
    description: str
    status_code: int


class Input(TypedDict, total=False):
    failures: list[Failure]
    attempted: int
    http_status: int
    proxy_code: str


def run(input_value: Input) -> dict[str, int | str] | int:
    failures = input_value.get("failures")
    attempted = input_value.get("attempted")
    if failures is not None and attempted is not None:
        records = tuple(
            RosterWriteFailure(
                description=failure["description"],
                status_code=failure["status_code"],
            )
            for failure in failures
        )
        error = SCIMRosterSyncError(records, attempted=attempted)
        return {"status_code": error.status_code, "text": str(error)}
    http_status = input_value.get("http_status")
    if http_status is not None:
        return _roster_write_status(
            HTTPException(status_code=http_status, detail="failed")
        )
    proxy_code = input_value.get("proxy_code")
    if proxy_code is not None:
        return _roster_write_status(
            ProxyException(
                message="failed",
                type="failed",
                param=None,
                code=proxy_code,
            )
        )
    return _roster_write_status(RuntimeError("failed"))
