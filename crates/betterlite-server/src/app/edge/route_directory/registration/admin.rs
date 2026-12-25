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
];
