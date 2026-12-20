pub(super) const RESOURCE_ROUTE_PATTERNS: [&str; 5] = [
    "/models/{model_id}",
    "/v1/models/{model_id}",
    "/files/{file_id:path}",
    "/v1/files/{file_id:path}",
    "/{provider}/v1/files/{file_id:path}",
];

// Customer writes and their end_user aliases, served by routes/customer_create and customer_update.
pub(super) const CUSTOMER_WRITE_ROUTES: [&str; 10] = [
    "/customer/new",
    "/end_user/new",
    "/customer/block",
    "/end_user/block",
    "/customer/unblock",
    "/end_user/unblock",
    "/customer/update",
    "/end_user/update",
    "/customer/delete",
    "/end_user/delete",
];

// budget_management_endpoints registers all six; LiteLLM's route table names only the two GET paths
pub(super) const BUDGET_ROUTES: [&str; 6] = [
    "/budget/new",
    "/budget/update",
    "/budget/info",
    "/budget/delete",
    "/budget/settings",
    "/budget/list",
];
