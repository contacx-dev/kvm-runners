//! Keeps each pool at its size (PLAN §7.6).

pub mod execute;
#[cfg(test)]
mod host_test;
mod observe;
mod plan;
mod rollout;
