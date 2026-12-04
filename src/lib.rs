//! Agent Load Balancer: runs the official AI coding CLIs inside
//! pseudo-terminals and shows them in one terminal app.
//!
//! Ban-safety rule for every module: alb only starts the vendor's own
//! program as the user and reads what it draws. Nothing here may read a
//! vendor login token or call a vendor API.

pub mod app;
pub mod checkpoint;
pub mod config;
pub mod history;
pub mod host;
pub mod keys;
pub mod limits;
pub mod memory;
pub mod mirror;
pub mod pane;
pub mod prompt;
pub mod quota;
pub mod ready;
pub mod router;
pub mod talk;
pub mod term;
pub mod transcript;
pub mod ui;
pub mod workspace;
