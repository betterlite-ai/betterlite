pub mod mint;
pub mod refresh;
use crate::mcp::active_subjects::{ActiveSubjects, SubjectStore};
use crate::mcp::credential_write::JwtAdmission;
use crate::mcp::request_admission::derived_keys::DerivedKeys;
use secrecy::SecretString;
use std::sync::Arc;

#[derive(Clone)]
pub struct BridgeMintSettings {
    pub master_key: Option<SecretString>,
    pub jwt_client_field_set: bool,
    // Sharing with admission avoids repeating scrypt within a settings generation.
    pub derived_keys: Arc<DerivedKeys>,
}
pub struct BridgePrep<S, J>
where
    S: SubjectStore,
    J: JwtAdmission,
{
    pub subjects: ActiveSubjects<S>,
    pub jwt: J,
    pub settings: BridgeMintSettings,
}
