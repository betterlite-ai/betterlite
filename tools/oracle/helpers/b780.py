from importlib import import_module
from pathlib import Path
from typing import Final, Protocol, cast

from litellm.proxy._types import LitellmUserRoles, UserAPIKeyAuth

__path__ = [str(Path(__file__).with_suffix(""))]

from b780.fixtures.types import Answer, Caller, Input


class Harness(Protocol):
    def run_input(self, input_value: Input, auth: UserAPIKeyAuth) -> Answer: ...


HARNESS: Final[Harness] = cast(Harness, import_module("b780.fixtures.harness"))  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/management_endpoints/key_management_endpoints.py#L6181-L6278


def caller_auth(caller: Caller) -> UserAPIKeyAuth:
    role = caller["user_role"]
    parsed = None if role is None else LitellmUserRoles(role)
    return UserAPIKeyAuth(user_id=caller["user_id"], user_role=parsed)


def run(input_value: Input) -> Answer:
    auth = caller_auth(input_value["caller"])
    return HARNESS.run_input(input_value, auth)
