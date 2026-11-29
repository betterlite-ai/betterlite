use thiserror::Error;

// RouterErrors.no_deployments_with_tag_routing, with the model and tags LiteLLM appends to it.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum TagRoutingError {
    #[error(
        "Not allowed to access model due to tags configuration. Passed model={model} and tags={tags}"
    )]
    NoDeployments { model: String, tags: String },
}

// Python renders the tag list with repr's single quotes, so the message keeps the shape callers match on.
#[must_use]
pub fn render_tags(tags: &[String]) -> String {
    let mut rendered = String::from("[");
    for (index, tag) in tags.iter().enumerate() {
        if index > 0 {
            rendered.push_str(", ");
        }
        rendered.push('\'');
        for character in tag.chars() {
            if character == '\\' || character == '\'' {
                rendered.push('\\');
            }
            rendered.push(character);
        }
        rendered.push('\'');
    }
    rendered.push(']');
    rendered
}
