//! Drives the compiled `target/release/litevm` against real VMs and private stores.
#[path = "vm/support.rs"]
mod support;
#[path = "vm/recovery.rs"]
mod recovery;
#[path = "vm/lifecycle.rs"]
mod lifecycle;
#[path = "vm/jobs.rs"]
mod jobs;
#[path = "vm/smoke.rs"]
mod smoke;
#[path = "vm/cli.rs"]
mod cli;
