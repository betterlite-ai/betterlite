use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(from = "bool", into = "bool")]
pub enum DatabaseFixture {
    #[default]
    Absent,
    UnknownKey,
}

impl From<bool> for DatabaseFixture {
    fn from(value: bool) -> Self {
        if value {
            Self::UnknownKey
        } else {
            Self::Absent
        }
    }
}

impl From<DatabaseFixture> for bool {
    fn from(value: DatabaseFixture) -> Self {
        match value {
            DatabaseFixture::Absent => false,
            DatabaseFixture::UnknownKey => true,
        }
    }
}
