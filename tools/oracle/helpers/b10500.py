from typing import Literal, TypedDict

from litellm._redis import (
    _get_redis_env_kwarg_mapping,  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/_redis.py#L192-L196
)


class Input(TypedDict):
    operation: Literal["environment_names"]


class Answer(TypedDict):
    names: list[str]


def run(_input_value: Input) -> Answer:
    names: list[str] = sorted(_get_redis_env_kwarg_mapping())  # type: ignore[no-untyped-call, misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/_redis.py#L192-L196
    return {"names": names}
