// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://ante.run/favicon.png",
    html_favicon_url = "https://ante.run/favicon.png"
)]

pub mod id;
pub mod msg;

pub use id::Id;
pub use msg::*;
