use std::sync::Arc;

use rand::Rng;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::BackgroundJobInputs;
use crate::background_jobs::ports::BackgroundScheduler;
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::cleanup_schedule::ports::CleanupRegistration;
use crate::cleanup_schedule::register::register_cleanup_job;
use crate::cleanup_schedule::trigger::ScheduleContext;
use crate::scheduled_job_stagger::apply::apply_scheduled_job_stagger;
use crate::scheduled_job_stagger::identity::SystemIdentityEnvironment;
use crate::scheduled_job_stagger::timing::log_job_submitted;

pub(super) fn register<R>(
    scheduler: &mut dyn BackgroundScheduler,
    inputs: &BackgroundJobInputs,
    rng: &mut R,
) -> Result<(), BackgroundJobError>
where
    R: Rng + ?Sized,
{
    {
        let context = ScheduleContext {
            stagger: &inputs.stagger,
            identity: &inputs.stagger_identity,
            now: inputs.clock.now(),
            timezone: inputs.cleanup_timezone.as_deref(),
            database: &inputs.timezones,
        };
        let mut state = CleanupScheduleState::default();
        let mut registration = CleanupRegistration {
            scheduler: &mut *scheduler,
            settings: &inputs.general_settings,
            context,
            job: Arc::clone(&inputs.handles.cleanup),
        };
        register_cleanup_job(&mut registration, rng, &mut state)?;
    }

    let listener_clock = Arc::clone(&inputs.clock);
    scheduler.add_submission_listener(Box::new(move |event| {
        let started = listener_clock.now();
        log_job_submitted(event, &|| started);
    }));

    drop(apply_scheduled_job_stagger(
        &mut *scheduler,
        &inputs.stagger,
        Some(&inputs.stagger_identity),
        &inputs.environment,
        &SystemIdentityEnvironment,
    ));

    scheduler.start_scheduler();
    tracing::info!(
        "APScheduler started with memory leak prevention settings: removed jitter, increased intervals, misfire_grace_time={}",
        inputs.defaults.misfire_grace_seconds
    );
    Ok(())
}
