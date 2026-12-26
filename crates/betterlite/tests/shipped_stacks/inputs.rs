pub(super) const SOURCE_IMAGE: &str = "packaging/docker/Dockerfile";
pub(super) const DATABASE_IMAGE: &str = "packaging/docker/Dockerfile.database";
pub(super) const NON_ROOT_IMAGE: &str = "packaging/docker/Dockerfile.non_root";
pub(super) const PUBLISHED_PACKAGE: &str =
    "packaging/docker/build_from_pip/Dockerfile.build_from_pip";

#[derive(Clone, Copy, Debug)]
pub(super) enum Stack {
    Root,
    Hardened,
    Quickstart,
    Tracing,
}

impl Stack {
    pub(super) const ALL: [Self; 4] = [Self::Root, Self::Hardened, Self::Quickstart, Self::Tracing];

    pub(super) const fn files(self) -> &'static [&'static str] {
        match self {
            Self::Root => &["packaging/docker/docker-compose.yml"],
            Self::Hardened => &[
                "packaging/docker/docker-compose.yml",
                "packaging/docker/docker-compose.hardened.yml",
            ],
            Self::Quickstart => &["packaging/docker/docker-compose.quickstart.yml"],
            Self::Tracing => &["packaging/docker/docker-compose.tracing.yml"],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Startup {
    Image(&'static str),
    Stack(Stack),
}
