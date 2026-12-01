use betterlite_config::sections::central_auth_checks::Settings;

use crate::auxiliary_routes::public_routes;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Exemption {
    // force_virtual_key_checks=true bypasses every exemption
    Forced,
    PublicRoute,
    PassThroughWithoutAuth,
    NoAuthDevMode,
    CustomAuthWithoutCommonChecks,
    None,
}

pub struct ExemptionInput<'input> {
    pub route: &'input str,
    pub force_virtual_key_checks: bool,
    pub settings: &'input Settings,
    // B741's additional public routes; the payout is premium-gated upstream, so it is supplied already decided
    pub additional_public_route: bool,
    // master_key unset and no JWT/OAuth2 auth configured
    pub no_auth_dev_mode: bool,
    // user_custom_auth is not None
    pub custom_auth_configured: bool,
}

// The four skips gate `_run_centralized_common_checks` before the first read, in the pinned order.
#[must_use]
pub fn exemption(input: &ExemptionInput<'_>) -> Exemption {
    if input.force_virtual_key_checks {
        return Exemption::Forced;
    }
    if public_routes().contains(input.route) || input.additional_public_route {
        return Exemption::PublicRoute;
    }
    if input.settings.pass_through_skips_common_checks(input.route) {
        return Exemption::PassThroughWithoutAuth;
    }
    if input.no_auth_dev_mode {
        return Exemption::NoAuthDevMode;
    }
    if input.custom_auth_configured && !input.settings.custom_auth_run_common_checks {
        return Exemption::CustomAuthWithoutCommonChecks;
    }
    Exemption::None
}

impl Exemption {
    // false answers that common checks run: only the forced verdict runs them past an exemption
    #[must_use]
    pub const fn skips(self) -> bool {
        match self {
            Self::Forced | Self::None => false,
            Self::PublicRoute
            | Self::PassThroughWithoutAuth
            | Self::NoAuthDevMode
            | Self::CustomAuthWithoutCommonChecks => true,
        }
    }
}
