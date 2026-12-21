//! clchat — LAN-only terminal chat library.
//!
//! The binary (`src/main.rs`) is a thin TUI shell over these modules; all
//! networking lives in [`net::manager`] behind bounded mpsc channels.

pub mod app;
pub mod net;
pub mod ui;
