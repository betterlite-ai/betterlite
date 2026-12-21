use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/v1/vector_stores", "vector_store_list"),
    ("POST", "/v1/vector_stores", "vector_store_create"),
    ("GET", "/vector_stores", "vector_store_list"),
    ("POST", "/vector_stores", "vector_store_create"),
    ("POST", "/v1/vector_stores/{*tail}", "vector_store_search"),
    ("GET", "/v1/vector_stores/{*tail}", "vector_store_retrieve"),
    ("POST", "/v1/vector_stores/{*tail}", "vector_store_update"),
    ("DELETE", "/v1/vector_stores/{*tail}", "vector_store_delete"),
    ("POST", "/vector_stores/{*tail}", "vector_store_search"),
    ("GET", "/vector_stores/{*tail}", "vector_store_retrieve"),
    ("POST", "/vector_stores/{*tail}", "vector_store_update"),
    ("DELETE", "/vector_stores/{*tail}", "vector_store_delete"),
    ("GET", "/v1/indexes", "index_list"),
    ("POST", "/v1/indexes", "index_create"),
];
