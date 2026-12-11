from typing import Final

from litellm.proxy._types import JWTAuthBuilderResult
from litellm.proxy.auth.handle_jwt import JWTAuthManager
from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict

JsonRow = dict[str, JsonValue]


class Row(TypedDict):
    user_role: str | None
    user_id: str | None
    user_email: str | None
    team_id: str | None
    org_id: str | None
    end_user_id: str | None
    agent_id: str | None
    jwt_claims: JsonRow
    user_tpm_limit: int | None
    user_rpm_limit: int | None


ROW: Final[TypeAdapter[Row]] = TypeAdapter(Row)


class Input(TypedDict):
    token: str
    is_proxy_admin: bool
    claims: JsonRow
    team_id: NotRequired[str]
    user_id: NotRequired[str]
    user_email: NotRequired[str]
    org_id: NotRequired[str]
    end_user_id: NotRequired[str]
    agent_id: NotRequired[str]


def builder_result(input_value: Input) -> JWTAuthBuilderResult:
    return JWTAuthBuilderResult(
        is_proxy_admin=input_value["is_proxy_admin"],
        team_object=None,
        user_object=None,
        end_user_object=None,
        org_object=None,
        token=input_value["token"],
        team_id=input_value.get("team_id"),
        user_id=input_value.get("user_id"),
        user_email=input_value.get("user_email"),
        end_user_id=input_value.get("end_user_id"),
        org_id=input_value.get("org_id"),
        team_membership=None,
        jwt_claims=input_value["claims"],
        agent_id=input_value.get("agent_id"),
    )


def run(input_value: Input) -> Row:
    auth = JWTAuthManager.user_api_key_auth_from_result(builder_result(input_value))
    return ROW.validate_json(auth.model_dump_json())
