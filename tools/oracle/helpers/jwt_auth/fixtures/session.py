from typing import Final

from litellm.proxy._types import JWTAuthBuilderResult
from litellm.proxy.auth.handle_jwt import JWTAuthManager
from pydantic import JsonValue, TypeAdapter
from typing_extensions import NotRequired, TypedDict

JsonRow = dict[str, JsonValue]
FIELDS: Final = (
    "user_role",
    "user_id",
    "user_email",
    "team_id",
    "org_id",
    "end_user_id",
    "agent_id",
    "jwt_claims",
    "user_tpm_limit",
    "user_rpm_limit",
)
ROW: Final[TypeAdapter[JsonRow]] = TypeAdapter(JsonRow)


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


def run(input_value: Input) -> JsonValue:
    auth = JWTAuthManager.user_api_key_auth_from_result(builder_result(input_value))
    dumped = ROW.validate_json(auth.model_dump_json())
    return ROW.validate_python({name: dumped.get(name) for name in FIELDS})
