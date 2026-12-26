use std::error::Error;

pub(crate) fn failure_traceback(error: &dyn Error, message: &str) -> String {
    let mut rendered = message.to_owned();
    let mut cause = error.source();
    while let Some(source) = cause {
        rendered.push_str("\nCaused by: ");
        rendered.push_str(&source.to_string());
        cause = source.source();
    }
    rendered
}
