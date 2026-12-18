//! Tests for the body pipeline.
//!
//! The pipeline does no work of its own, so these tests play every other part:
//! the header line, the peers, the verifier and the state. Time is an argument,
//! so no test sleeps.

mod chain;
mod prop;
mod sim;
mod steps;
mod vectors;
