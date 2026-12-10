#![deny(unsafe_code)]

pub mod attendance;
pub mod commands;
pub mod framework_error;
pub mod instance_lock;
pub mod maintenance;
pub mod migrations;
pub mod panel;
pub mod presentation;
pub mod profile_csv;
pub mod repository;

use sqlx::SqlitePool;

pub use attendance_shared::{config, database, text, time};
pub mod auto_end;
pub mod wal_anchor;

pub struct Data {
    pub database: SqlitePool,
    pub guild_id: u64,
    pub application_id: u64,
    /// Serializes panel installation, relocation and cleanup. Shared with
    /// the housekeeping task, which runs outside the framework.
    pub panel_management: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Cached panel location and relocation coalescing, shared with
    /// the startup recovery and the relocation worker.
    pub panel_state: std::sync::Arc<panel::PanelState>,
}

pub type Error = anyhow::Error;
pub type Context<'a> = poise::Context<'a, Data, Error>;
