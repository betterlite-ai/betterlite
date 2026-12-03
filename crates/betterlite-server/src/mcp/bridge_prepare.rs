pub mod mint;
pub mod refresh;
use crate::mcp::active_subjects::{ActiveSubjects, SubjectStore};
use crate::mcp::credential_write::JwtAdmission;
use secrecy::SecretString;

pub struct BridgeMintSettings {
    pub master_key: Option<SecretString>,
    pub jwt_client_field_set: bool,
}
pub struct BridgePrep<S: SubjectStore, J: JwtAdmission> {
    pub subjects: ActiveSubjects<S>,
    pub jwt: J,
    pub settings: BridgeMintSettings,
}
