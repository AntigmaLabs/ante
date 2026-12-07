// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! One prompt, with the reply printed as it streams in.
//!
//! ```sh
//! OPENAI_API_KEY=... cargo run -p ante-llm --example stream
//! ```
//!
//! Built for Ante: <https://ante.run>

use ante_llm::auth::{AuthedClient, Placement};
use ante_llm::client::{ChatClient, Client};
use ante_llm::error::LlmError;
use ante_llm::openai::{self, OpenAi};
use ante_llm::types::{ChatRequest, StreamEvent};
use futures_util::StreamExt;

#[tokio::main]
async fn main() -> Result<(), LlmError> {
    let key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY");
    let http = AuthedClient::static_key(reqwest::Client::new(), Placement::Bearer, key);
    let client = OpenAi::new(Client::new(openai::BASE_URL, http));

    let request = ChatRequest::new("gpt-6-luna")
        .with_system("Answer in one line.")
        .with_user_text("Say hello in five words.");

    let mut stream = client.stream_chat(request).await?;
    while let Some(event) = stream.next().await {
        match event? {
            StreamEvent::TextDelta(text) => print!("{text}"),
            StreamEvent::MessageStop { usage, .. } => {
                println!("\n{} output tokens", usage.output_tokens)
            }
            _ => {}
        }
    }
    Ok(())
}
