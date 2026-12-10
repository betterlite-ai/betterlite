from typing import Final

from fastapi import HTTPException
from litellm.proxy._types import ProxyException
from pydantic import BaseModel

from .fakes import FakeRow
from .wire import (
    JSON_OBJECT,
    OPTIONAL_TEXT,
    CredentialReport,
    ErrorReport,
    RowReport,
    StoredInput,
)

REPORTED_PARAMS: Final = (
    "api_base",
    "litellm_credential_name",
    "max_tokens",
    "model",
    "temperature",
    "tpm",
)


class RaisedHttp(BaseModel):
    status_code: int
    detail: dict[str, str] | str


def model_name_of(value: str | None) -> str | None:
    if value is None:
        return None
    parsed = JSON_OBJECT.validate_json(value)
    return OPTIONAL_TEXT.validate_python(parsed.get("model_name"))


def row_report(row: FakeRow | None, stored: StoredInput | None) -> RowReport | None:
    if row is None:
        return None
    unchanged = False
    if stored is not None:
        before = stored["litellm_params"].get("litellm_credential_name")
        unchanged = before == row.litellm_params.get("litellm_credential_name")
    present = "litellm_credential_name" in row.litellm_params
    return RowReport(
        model_name=row.model_name,
        blocked=row.blocked,
        model_info={key: value for key, value in row.model_info.items() if key != "id"},
        params=sorted(key for key in row.litellm_params if key in REPORTED_PARAMS),
        credential=CredentialReport(present=present, unchanged=unchanged),
        updated_by=row.updated_by,
    )


def http_error_report(raised: HTTPException) -> ErrorReport:
    view = RaisedHttp.model_validate(raised, from_attributes=True)
    match view.detail:
        case str():
            return ErrorReport(
                kind="http",
                status=view.status_code,
                type=None,
                param=None,
                message=view.detail,
            )
        case dict():
            return ErrorReport(
                kind="http",
                status=view.status_code,
                type=None,
                param=None,
                message=view.detail["error"],
            )


def proxy_error_report(raised: ProxyException) -> ErrorReport:
    carried = raised.code
    return ErrorReport(
        kind="proxy",
        status=int(carried) if carried.isdigit() else 0,
        type=raised.type,
        param=raised.param,
        message=raised.message,
    )
