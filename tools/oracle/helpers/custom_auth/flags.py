import logging
from typing import Final

from litellm.proxy.auth import auth_utils
from typing_extensions import override

from .wire import Call, LogFlagsAnswer, WarningCall


class CapturingHandler(logging.Handler):
    def __init__(self) -> None:
        super().__init__()
        self.messages: Final[list[str]] = []

    @override
    def emit(self, record: logging.LogRecord) -> None:
        self.messages.append(record.getMessage())


def warning_text(
    logger: logging.Logger, handler: CapturingHandler, warning: WarningCall
) -> str | None:
    before = len(handler.messages)
    auth_utils.warn_once_if_custom_auth_skips_common_checks(
        custom_auth_configured=warning["custom_auth_configured"],
        run_common_checks=warning["run_common_checks"],
        logger=logger,
    )
    return handler.messages[-1] if len(handler.messages) > before else None


def reservation_text(
    logger: logging.Logger, handler: CapturingHandler, *, disabled: bool
) -> str | None:
    before = len(handler.messages)
    auth_utils.log_once_if_budget_reservation_disabled(disabled=disabled, logger=logger)
    return handler.messages[-1] if len(handler.messages) > before else None


def log_flags(call: Call) -> LogFlagsAnswer:
    logger = logging.getLogger("oracle-custom-auth")
    logger.propagate = False
    logger.setLevel(logging.DEBUG)
    handler = CapturingHandler()
    logger.addHandler(handler)
    warnings = call.get("warning_calls")
    warning_messages = (
        []
        if warnings is None
        else [warning_text(logger, handler, warning) for warning in warnings]
    )
    reservations = call.get("reservation_calls")
    reservation_messages = (
        []
        if reservations is None
        else [
            reservation_text(logger, handler, disabled=disabled)
            for disabled in reservations
        ]
    )
    return LogFlagsAnswer(
        warning_messages=warning_messages,
        reservation_messages=reservation_messages,
    )
