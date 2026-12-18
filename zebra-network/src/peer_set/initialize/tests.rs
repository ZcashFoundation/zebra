//! Tests for zebra-network initialization

#![allow(clippy::unwrap_in_result)]

mod lifecycle;
mod vectors;

impl super::InitialConnections {
    fn empty() -> Self {
        Self {
            active: super::ActiveConnectionCounter::new_counter(),
            untried: Default::default(),
            dialed: Default::default(),
        }
    }
}
