//! UPilot-mini：盯着一个目录，新文件用 SHA1 秒传到 115。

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
pub mod strm;
pub mod uploader;
pub mod value;
mod watch;
pub mod yaml;
