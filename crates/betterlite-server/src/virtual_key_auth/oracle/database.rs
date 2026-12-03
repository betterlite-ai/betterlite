use serde::{Deserialize, Serialize, Serializer};

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(from = "bool")]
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

impl Serialize for DatabaseFixture {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(matches!(self, Self::UnknownKey))
    }
}
