// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

#![doc(
    html_logo_url = "https://ante.run/favicon.png",
    html_favicon_url = "https://ante.run/favicon.png"
)]

//! Rust SDK for Ante.
//!
//! A [`Client`] is one connection to an Ante host: it sends [`protocol::Op`]s
//! and receives [`protocol::EventMsg`]s. Obtain one with [`connect`] against
//! an [`Endpoint`] — where a host is reachable — or, inside a process that
//! hosts sessions itself, from that host directly. Both paths yield the same
//! type and carry the same wire types, so a client observes no difference.

mod client;
mod connect;
mod endpoint;

pub use ante_protocol_shape as protocol;
pub use client::{Client, Closed, EventReceiver, OpSender};
pub use connect::{ConnectError, ConnectOptions, connect};
pub use endpoint::{Endpoint, EndpointParseError};
