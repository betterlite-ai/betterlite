use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::entity_model_access::key::can_key_call_model;
use betterlite_auth::entity_model_access::org::can_org_access_model;
use betterlite_auth::entity_model_access::project::can_project_access_model;
use betterlite_auth::entity_model_access::team::{TeamAccessRequest, can_team_access_model};
use betterlite_auth::identity_grants::team_grants::{ModelAliasMap, team_json_columns};
use betterlite_auth::membership_load::error::MembershipLoadError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::team_budget_admission::member_scope::check_team_member_model_access;
use betterlite_auth::team_budget_admission::sources::Membership;
use betterlite_auth::team_budget_admission::{TeamAdmission, TeamRequest};
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::resource_rows::project::ProjectTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::strategy_router_kind::classify_strategy_router_model;
use betterlite_server_base::router_dependencies::dependencies::strategy_router_dependencies;
use betterlite_server_base::router_dependencies::{
    StrategyRouterDependency, StrategyRouterDependencyRole,
};

use super::body::text;
use super::caller::MemberRouterCaller;
use super::error::{MemberRouterError, ObjectReadError};

// the three reads _load_member_auto_router_dependency_objects makes through prisma
#[async_trait]
pub trait DependencyObjectRows: Send + Sync {
    async fn team_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipLoadError>;

    async fn organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, ObjectReadError>;

    async fn project(&self, project_id: &str) -> Result<Option<ProjectTable>, ObjectReadError>;
}

// MemberAutoRouterDependencyObjects: the membership row and the optional org and project rows
#[derive(Debug, Clone, Default)]
struct DependencyObjects {
    membership: Option<LiteLLMTeamMembership>,
    organization: Option<OrganizationTable>,
    project: Option<ProjectTable>,
}

// CatalogLookup's inferred_provider is a bare dyn Fn, so the services hold its parts and build the lookup per read
pub struct MemberCatalog<'catalog> {
    pub catalog: &'catalog DeploymentCatalog,
    pub model_group_alias: &'catalog AliasMap,
    pub routing_groups: &'catalog RoutingGroupIndex,
    pub inferred_provider: &'catalog (dyn Fn(&str) -> Option<String> + Send + Sync),
}

impl MemberCatalog<'_> {
    #[must_use]
    pub fn lookup(&self) -> CatalogLookup<'_> {
        CatalogLookup {
            catalog: self.catalog,
            model_group_alias: self.model_group_alias,
            routing_groups: self.routing_groups,
            inferred_provider: self.inferred_provider,
        }
    }
}

// the collaborators B343 wires: the SQL port, the shared admission, the model catalog and the cipher
pub struct MemberRouterServices<'service> {
    pub objects: Option<&'service dyn DependencyObjectRows>,
    pub admission: &'service TeamAdmission<'service>,
    pub catalog: MemberCatalog<'service>,
    pub lookup: Option<&'service TeamLookup>,
    pub cipher: &'service DbCipher,
}

fn dependency_source(config: &JsonObject, default_model: Option<&str>) -> JsonObject {
    let mut source = JsonObject::new();
    source.insert(
        "model".to_owned(),
        Json::Text("auto_router/complexity_router".to_owned()),
    );
    source.insert(
        "complexity_router_config".to_owned(),
        Json::Object(config.clone()),
    );
    source.insert(
        "complexity_router_default_model".to_owned(),
        default_model.map_or(Json::Null, |name| Json::Text(name.to_owned())),
    );
    source
}

async fn load_objects(
    caller: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
    services: &MemberRouterServices<'_>,
) -> Result<DependencyObjects, MemberRouterError> {
    let Some(rows) = services.objects else {
        return Err(MemberRouterError::NoDatabase);
    };
    let team_id = team.fields.base.team_id.as_str();
    let membership = match caller.user_id.as_deref() {
        Some(user_id) => rows
            .team_membership(user_id, team_id)
            .await
            .map_err(MemberRouterError::MembershipRead)?,
        None => None,
    };
    let organization = match team.fields.base.organization_id.as_deref() {
        Some(organization_id) => rows.organization(organization_id).await?,
        None => None,
    };
    if team.fields.base.organization_id.is_some() && organization.is_none() {
        return Err(MemberRouterError::OrganizationUnavailable);
    }
    let project = match caller.project_id.as_deref() {
        Some(project_id) => rows.project(project_id).await?,
        None => None,
    };
    Ok(DependencyObjects {
        membership,
        organization,
        project,
    })
}

struct DependencyCheck<'check> {
    team: &'check LiteLLMTeamTable,
    scoped_actor: &'check UserAPIKeyAuth,
    objects: &'check DependencyObjects,
    aliases: &'check ModelAliasMap,
    services: &'check MemberRouterServices<'check>,
}

impl DependencyCheck<'_> {
    fn target_is_configured(
        &self,
        dependency: &StrategyRouterDependency,
    ) -> Result<(), MemberRouterError> {
        if dependency.role == StrategyRouterDependencyRole::Evaluation {
            return Ok(());
        }
        let team_id = Some(self.team.fields.base.team_id.as_str());
        let lookup = self.services.catalog.lookup();
        let deployments = lookup
            .get_model_list(Some(dependency.model_name.as_str()), team_id)
            .map_err(MemberRouterError::Lookup)?;
        let strategy = deployments.iter().any(|deployment| {
            classify_strategy_router_model(
                text(deployment.litellm_params.get("model")).unwrap_or_default(),
            )
            .is_some()
        });
        if deployments.is_empty() || strategy {
            return Err(MemberRouterError::TargetNotConfigured {
                model: dependency.model_name.clone(),
            });
        }
        Ok(())
    }

    async fn grants(&self, dependency: &StrategyRouterDependency) -> Result<(), MemberRouterError> {
        self.entity_grants(dependency).await?;
        self.object_grants(dependency)
    }

    // the team, key and loaded-membership grants every dependency passes through
    async fn entity_grants(
        &self,
        dependency: &StrategyRouterDependency,
    ) -> Result<(), MemberRouterError> {
        let requested = RequestedModels::One(dependency.model_name.clone());
        can_team_access_model(
            &requested,
            &TeamAccessRequest {
                team: Some(self.team),
                team_aliases: self.aliases,
                key_aliases: &BTreeMap::new(),
                lookup: self.services.lookup,
            },
            self.services.admission.models,
        )
        .await?;
        can_key_call_model(
            &requested,
            self.scoped_actor,
            self.services.admission.models,
            self.services.lookup,
        )
        .await?;
        let member_request = TeamRequest {
            team: Some(self.team),
            token: Some(self.scoped_actor),
            user_email: None,
            model: &requested,
            membership: Membership::Loaded(self.objects.membership.clone().map(Box::new)),
        };
        check_team_member_model_access(self.services.admission, &member_request)
            .await
            .map_err(|error| MemberRouterError::Denied(EntityModelAccessError::from_member(error)))
    }

    // the optional organization and project allowlists, when the caller's team has those rows
    fn object_grants(
        &self,
        dependency: &StrategyRouterDependency,
    ) -> Result<(), MemberRouterError> {
        let requested = RequestedModels::One(dependency.model_name.clone());
        let aliases = BTreeMap::new();
        let organization = self.objects.organization.as_ref();
        if let Some(row) = organization {
            can_org_access_model(
                &requested,
                Some(row),
                &aliases,
                self.services.admission.models,
            )?;
        }
        let project = self.objects.project.as_ref();
        if let Some(row) = project {
            can_project_access_model(
                &requested,
                Some(row),
                &aliases,
                self.services.admission.models,
            )?;
        }
        Ok(())
    }

    async fn check(&self, dependency: &StrategyRouterDependency) -> Result<(), MemberRouterError> {
        self.target_is_configured(dependency)?;
        self.grants(dependency).await
    }
}

// authorize_member_auto_router_dependencies: team blocked, the scoped actor, the rows, then each dependency
pub async fn authorize_router_dependencies(
    config: &JsonObject,
    default_model: Option<&str>,
    caller: &MemberRouterCaller,
    team: &LiteLLMTeamTable,
    services: &MemberRouterServices<'_>,
) -> Result<(), MemberRouterError> {
    if team.fields.base.blocked {
        return Err(MemberRouterError::TeamBlocked);
    }
    let team_id = team.fields.base.team_id.as_str();
    let aliases = team_json_columns(team).model_aliases.unwrap_or_default();
    let scoped_actor = caller.scoped(team, &aliases)?;
    let objects = load_objects(caller, team, services).await?;
    let project_available = objects
        .project
        .as_ref()
        .is_some_and(|row| row.team_id.as_deref() == Some(team_id) && !row.blocked);
    if caller.project_id.is_some() && !project_available {
        return Err(MemberRouterError::ProjectUnavailable);
    }
    let check = DependencyCheck {
        team,
        scoped_actor: &scoped_actor,
        objects: &objects,
        aliases: &aliases,
        services,
    };
    for dependency in strategy_router_dependencies(&dependency_source(config, default_model)) {
        check.check(&dependency).await?;
    }
    Ok(())
}
