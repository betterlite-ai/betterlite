from litellm.proxy._types import ProxyException, UserAPIKeyAuth
from litellm.proxy.auth import auth_exception_handler
from pydantic import JsonValue, ValidationError

from .wire import (
    JSON_OBJECT,
    VALIDATED_FIELDS,
    Call,
    OutcomeView,
    RaisedView,
    ValidateAnswer,
)


def validate_result(call: Call) -> ValidateAnswer:
    responses = call.get("responses")
    answers = [] if responses is None else [outcome(response) for response in responses]
    return ValidateAnswer(outcomes=answers)


def outcome(response: JsonValue) -> OutcomeView:
    try:
        token = UserAPIKeyAuth.model_validate(response)  # type: ignore[misc]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/_types.py#L3356
    except ValidationError as error:
        exception = auth_exception_handler._as_proxy_exception(error)  # noqa: SLF001  # pyright: ignore[reportPrivateUsage]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/proxy/auth/auth_exception_handler.py#L47
        return OutcomeView(
            accepted=False,
            fields=None,
            error_type=exception.type,
            code=exception.code,
            param=exception.param,
            authentication_prefix=exception.message.startswith("Authentication Error, "),
        )
    dumped = JSON_OBJECT.validate_json(token.model_dump_json())
    return OutcomeView(
        accepted=True,
        fields={name: dumped.get(name) for name in VALIDATED_FIELDS},
        error_type=None,
        code=None,
        param=None,
        authentication_prefix=False,
    )


def raised_view(exception: ProxyException) -> RaisedView:
    return RaisedView(
        type=exception.type,
        code=exception.code,
        param=exception.param,
        message=exception.message,
    )
