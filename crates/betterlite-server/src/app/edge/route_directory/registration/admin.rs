use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/debug/asyncio-tasks", "get_active_tasks_stats"),
    (
        "GET",
        "/memory-usage-in-mem-cache",
        "memory_usage_in_mem_cache",
    ),
    (
        "GET",
        "/memory-usage-in-mem-cache-items",
        "memory_usage_in_mem_cache_items",
    ),
    ("GET", "/debug/memory/summary", "get_memory_summary"),
    ("GET", "/debug/memory/details", "get_memory_details"),
    (
        "POST",
        "/debug/memory/gc/configure",
        "configure_gc_thresholds_endpoint",
    ),
    ("GET", "/otel-spans", "get_otel_spans"),
    ("GET", "/memory-usage", "memory_usage"),
    ("GET", "/prompts/list", "list_prompts"),
    (
        "GET",
        "/prompts/{prompt_id}/versions",
        "get_prompt_versions",
    ),
    ("GET", "/prompts/{prompt_id}", "get_prompt_info"),
    ("GET", "/prompts/{prompt_id}/info", "get_prompt_info"),
    ("POST", "/prompts", "create_prompt"),
    ("PUT", "/prompts/{prompt_id}", "update_prompt"),
    ("PATCH", "/prompts/{prompt_id}", "patch_prompt"),
    ("DELETE", "/prompts/{prompt_id}", "delete_prompt"),
    ("GET", "/", "home"),
    ("GET", "/adaptive_router/state", "get_adaptive_router_state"),
    ("POST", "/reload/model_cost_map", "reload_model_cost_map"),
    (
        "POST",
        "/schedule/model_cost_map_reload",
        "schedule_model_cost_map_reload",
    ),
    (
        "DELETE",
        "/schedule/model_cost_map_reload",
        "cancel_model_cost_map_reload",
    ),
    (
        "GET",
        "/schedule/model_cost_map_reload/status",
        "get_model_cost_map_reload_status",
    ),
    ("GET", "/model/cost_map/source", "get_model_cost_map_source"),
    (
        "POST",
        "/reload/anthropic_beta_headers",
        "reload_anthropic_beta_headers",
    ),
    (
        "POST",
        "/schedule/anthropic_beta_headers_reload",
        "schedule_anthropic_beta_headers_reload",
    ),
    (
        "DELETE",
        "/schedule/anthropic_beta_headers_reload",
        "cancel_anthropic_beta_headers_reload",
    ),
    (
        "GET",
        "/schedule/anthropic_beta_headers_reload/status",
        "get_anthropic_beta_headers_reload_status",
    ),
    ("GET", "/model/streaming_metrics", "model_streaming_metrics"),
    ("GET", "/model/metrics", "model_metrics"),
    (
        "GET",
        "/model/metrics/slow_responses",
        "model_metrics_slow_responses",
    ),
    (
        "GET",
        "/model/metrics/exceptions",
        "model_metrics_exceptions",
    ),
    ("GET", "/model/settings", "model_settings"),
    ("GET", "/alerting/settings", "alerting_settings"),
];
