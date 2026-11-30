from typing import Final, NotRequired, TypedDict

import litellm
from litellm.integrations.SlackAlerting.slack_alerting import SlackAlerting
from litellm.types.integrations.slack_alerting import (
    AlertType,
    AlertTypeConfig,
    SlackAlertingArgs,
)
from pydantic import JsonValue, TypeAdapter
from typing_extensions import override

litellm.suppress_debug_info = True

JSON: Final = TypeAdapter(JsonValue)


class SettingsInput(TypedDict):
    alerting: list[str] | None
    alerting_threshold_seconds: float | None
    alert_types: list[AlertType]
    alerting_args: dict[str, JsonValue]
    alert_type_config: dict[str, dict[str, JsonValue]]
    alert_to_webhook_url: dict[AlertType, list[str] | str] | None


class UpdateInput(TypedDict, total=False):
    alerting: list[str] | None
    alerting_threshold_seconds: float | None
    alert_types: list[AlertType] | None
    alerting_args: dict[str, JsonValue] | None
    alert_type_config: dict[str, dict[str, JsonValue]] | None
    alert_to_webhook_url: dict[AlertType, list[str] | str] | None


class Input(TypedDict):
    settings: SettingsInput
    update: UpdateInput
    environment: NotRequired[dict[str, str]]


class RecordingAlerting(SlackAlerting):
    alerting: list[str] | None
    initial_args: SlackAlertingArgs
    flush_requests: list[str]

    def __init__(self, settings: SettingsInput) -> None:
        super().__init__(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/SlackAlerting/slack_alerting.py#L92-L96
            alerting_threshold=settings["alerting_threshold_seconds"],
            alerting=settings["alerting"],
            alert_types=settings["alert_types"],
            alert_to_webhook_url=settings["alert_to_webhook_url"],
            alerting_args=settings["alerting_args"],
            alert_type_config=settings["alert_type_config"],
        )
        self.alerting = settings["alerting"]
        self.initial_args = self.alerting_args
        self.flush_requests = []

    @override
    def _ensure_periodic_flush_task(self) -> None:
        if self.alerting_args is self.initial_args:
            self.flush_requests.append("destinations")
        else:
            self.flush_requests.append("args")


def apply_update(slack: RecordingAlerting, update: UpdateInput) -> bool:
    try:
        slack.update_values(  # pyright: ignore[reportUnknownMemberType]  # https://github.com/BerriAI/litellm/blob/d665dc1a6315847fcad6cc2c1264ceb47c06abce/litellm/integrations/SlackAlerting/slack_alerting.py#L139-L171
            alerting=update.get("alerting"),
            alerting_threshold=update.get("alerting_threshold_seconds"),
            alert_types=update.get("alert_types"),
            alert_to_webhook_url=update.get("alert_to_webhook_url"),
            alerting_args=update.get("alerting_args"),
            alert_type_config=update.get("alert_type_config"),
        )
    except ValueError:
        return True
    return False


def args_view(args: SlackAlertingArgs) -> JsonValue:
    view: dict[str, JsonValue] = {
        "daily_report_frequency": args.daily_report_frequency,
        "report_check_interval": args.report_check_interval,
        "budget_alert_ttl": args.budget_alert_ttl,
        "outage_alert_ttl": args.outage_alert_ttl,
        "region_outage_alert_ttl": args.region_outage_alert_ttl,
        "minor_outage_alert_threshold": args.minor_outage_alert_threshold,
        "major_outage_alert_threshold": args.major_outage_alert_threshold,
        "max_outage_alert_list_size": args.max_outage_alert_list_size,
        "log_to_console": args.log_to_console,
        "daily_spend_threshold": args.daily_spend_per_user_threshold,
        "monthly_spend_threshold": args.monthly_spend_per_user_threshold,
        "spend_anomaly_multiplier": args.spend_anomaly_multiplier,
        "spend_anomaly_baseline_days": args.spend_anomaly_baseline_days,
        "spend_anomaly_min_spend": args.spend_anomaly_min_spend,
        "user_spend_check_interval": args.user_spend_check_interval,
    }
    return view


def digest_view(config: dict[str, AlertTypeConfig]) -> JsonValue:
    view: dict[str, JsonValue] = {
        name: {"digest": entry.digest, "digest_interval": entry.digest_interval}
        for name, entry in config.items()
    }
    return view


def projection(slack: RecordingAlerting, *, resolution_failed: bool) -> JsonValue:
    view: dict[str, JsonValue] = {
        "alerting": JSON.validate_python(slack.alerting),
        "alerting_threshold_seconds": slack.alerting_threshold,
        "alert_types": JSON.validate_python(slack.alert_types),
        "alerting_args": args_view(slack.alerting_args),
        "alert_type_config": digest_view(slack.alert_type_config),
        "alert_to_webhook_url": JSON.validate_python(slack.alert_to_webhook_url),
        "flush_requests": JSON.validate_python(slack.flush_requests),
        "resolution_failed": resolution_failed,
    }
    return view


def run(input_value: Input) -> JsonValue:
    slack = RecordingAlerting(input_value["settings"])
    failed = apply_update(slack, input_value["update"])
    return projection(slack, resolution_failed=failed)
