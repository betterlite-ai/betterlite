#[must_use]
// the shape azure_speech_clean_path promises, shared by the fuzz target and the corpus replay
pub fn clean_path_holds(path: &str) -> bool {
    path.starts_with('/')
        && !path.contains("//")
        && path
            .split('/')
            .all(|segment| segment != "." && segment != "..")
}
