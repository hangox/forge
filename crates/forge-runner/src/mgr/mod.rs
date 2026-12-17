//! 出站：对 manager 的控制面客户端（docs/runner/00「模块架构」的 mgr/）。

pub mod client;

pub use client::{
    ActivePhase, AuthVerifyOutcome, ManagerClient, RegisterOutcome, RunnerReportStatus,
    VerifyReservationOutcome, WorkspaceReport,
};
