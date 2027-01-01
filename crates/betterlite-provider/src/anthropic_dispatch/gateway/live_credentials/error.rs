#[derive(Debug, thiserror::Error)]
pub(crate) enum CallerHeaderError {
    // one header map carries one Authorization value, so the other casings could reach neither the handler nor the upstream
    #[error(
        "the Authorization header is supplied under more than one casing and the first is not an Anthropic OAuth bearer"
    )]
    RepeatedAuthorization,
}
