pub mod handle;

pub mod registrations;

pub(crate) mod source;

pub(crate) mod standby;

pub(crate) mod tests;

pub(crate) use self::standby::ServingRouter;
pub(crate) use betterlite_router_ports::proxy_router::router;
