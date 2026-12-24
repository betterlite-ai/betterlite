pub mod counter;
pub mod failure;
pub mod keys;
pub mod success;
pub mod track;
pub mod usage;

mod tests;

use self::counter::CounterSink;

// the Router's counters: the success, response usage and async failure callbacks count through them
pub struct RouterObservations<'sinks> {
    pub counters: &'sinks dyn CounterSink,
}
