#![cfg(test)]

mod advisor;
mod auth;

const REQUEST_BODY: &str = "{\"model\":\"messages-test\",\"max_tokens\":16,\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}";
