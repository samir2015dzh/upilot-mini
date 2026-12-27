//! UPilot-mini 的 Rust 版。行为以 `app/` 下的 Python 版为准，`rust/tests/parity.py` 逐项比对。

pub mod auth;
pub mod cipher;
pub mod cleanup;
pub mod client;
pub mod cloud;
pub mod config;
pub mod control;
pub mod digest;
pub mod episode;
pub mod error;
pub mod http;
pub mod logging;
pub mod login;
pub mod multipart;
pub mod notify;
pub mod oss;
pub mod panel;
mod queries;
pub mod scanner;
pub mod service;
pub mod settings;
pub mod store;
pub mod uploader;
pub mod value;
pub mod yaml;
