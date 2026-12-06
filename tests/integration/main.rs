//! Consolidated integration test binary for process-clean integration suites.
//!
//! Consolidating these 7 suites into one test binary eliminates 6 redundant
//! Windows PE links and allows all 49 tests to share one runner thread pool
//! without changing any assertion or test coverage.
//!
//! Suites that require dedicated OS-process isolation stay standalone:
//! - `tests/worker_job_memory.rs` installs a custom `#[global_allocator]`.
//! - `tests/metadata_ui_journey.rs` mutates process-wide `NOMAYEAH_DATA_DIR`.

mod fixture_regression;
mod mcp_stdio;
mod metadata_edit_journal;
mod perf_bench_cli;
mod pipeline_metadata_integration;
mod session_worker;
mod ui_journey;
