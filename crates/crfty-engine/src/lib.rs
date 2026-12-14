#![forbid(unsafe_code)]

//! Process and filesystem integration for CRFty.
//!
//! This crate may depend on [`crfty_core`] but cannot depend on
//! user-interface frameworks.

type Blake2b128 = blake2::Blake2b<blake2::digest::consts::U16>;

pub mod ab_av1;
pub mod analysis;
pub mod config;
pub mod coordinator;
pub mod driver;
pub mod history_import;
pub mod history_store;
pub mod job;
pub mod libraries;
pub mod lock;
pub mod logging;
pub mod media;
pub mod os_actions;
pub mod output;
pub mod process_supervisor;
pub mod rate;
pub mod remux;
mod scan;
pub mod sentinel;
pub mod startup;
pub mod sync;
pub mod tools;
pub mod worker;

mod clock;
mod ffmpeg_progress;
mod filesystem;
#[cfg(target_os = "linux")]
mod linux_desktop;
mod power;
mod process;
mod redaction;
