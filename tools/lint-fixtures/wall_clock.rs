//! Rejected in the replica crate: reading the wall clock outside the clock
//! sampler, and naming a clock where a state machine executes.

pub trait Time {
    fn monotonic(&self) -> u64;
    fn realtime(&self) -> i64;
}

pub struct Replica {
    clock: u64,
}

impl Replica {
    pub fn timestamp<T: Time>(&self, time: &T) -> i64 {
        time.realtime()
    }

    pub fn execute<T: Time>(&mut self, time: &T) -> u64 {
        self.clock + time.monotonic()
    }
}
