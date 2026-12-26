// Copyright 2026 ShirokumaLH contributors
// Licensed under the Apache License, Version 2.0

//! Lightweight HTTPS ADBC driver for ShirokumaLH.
//!
//! The driver speaks the Edge SQL API over HTTP(S) with `Authorization: Bearer <PAT>`
//! and returns Arrow IPC results without conversion. It is intentionally separate from
//! the native Flight SQL adapter and the Cloudflare build.

mod cancel;
mod config;
mod control;
mod driver;
mod error;
mod http;
mod metadata;
mod reader;

pub use driver::{ShirokumaConnection, ShirokumaDatabase, ShirokumaDriver, ShirokumaStatement};

adbc_ffi::export_driver!(AdbcDriverShirokumalhInit, ShirokumaDriver);
