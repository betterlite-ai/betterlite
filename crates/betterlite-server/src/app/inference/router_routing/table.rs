pub(super) const TABLE_CALL_TYPES: [(&str, &str); 15] = [
    ("aresponses", "aresponses"),
    ("aget_responses", "aget_responses"),
    ("adelete_responses", "adelete_responses"),
    ("acancel_responses", "acancel_responses"),
    ("alist_input_items", "alist_input_items"),
    ("amoderation", "moderation"),
    ("arealtime_calls", "arealtime_calls"),
    (
        "acreate_realtime_client_secret",
        "acreate_realtime_client_secret",
    ),
    (
        "acreate_realtime_transcription_session",
        "acreate_realtime_transcription_session",
    ),
    ("avector_store_file_create", "avector_store_file_create"),
    ("avector_store_file_list", "avector_store_file_list"),
    ("avector_store_file_retrieve", "avector_store_file_retrieve"),
    ("avector_store_file_content", "avector_store_file_content"),
    ("avector_store_file_update", "avector_store_file_update"),
    ("avector_store_file_delete", "avector_store_file_delete"),
];
