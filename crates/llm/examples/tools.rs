// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! One tool call and its result: the model asks for the weather, the example
//! answers, and the model replies with what it learned.
//!
//! ```sh
//! OPENAI_API_KEY=... cargo run -p ante-llm --example tools
//! ```
//!
//! Built for Ante: <https://ante.run>

use ante_llm::auth::{AuthedClient, Placement};
use ante_llm::client::{ChatClient, Client};
use ante_llm::error::LlmError;
use ante_llm::openai::{self, OpenAi};
use ante_llm::types::{
    ChatRequest, Content, ContentPart, Message, ToolChoice, ToolDefinition, ToolResult,
};
use serde_json::json;

#[tokio::main]
async fn main() -> Result<(), LlmError> {
    let key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY");
    let http = AuthedClient::static_key(reqwest::Client::new(), Placement::Bearer, key);
    let client = OpenAi::new(Client::new(openai::BASE_URL, http));

    let weather = ToolDefinition {
        name: "get_weather".into(),
        description: Some("The current weather in a city.".into()),
        input_schema: json!({
            "type": "object",
            "properties": { "city": { "type": "string" } },
            "required": ["city"],
        }),
    };
    let mut request = ChatRequest::new("gpt-6-luna")
        .with_tools(vec![weather])
        .with_user_text("What's the weather in Lisbon?");
    request.tool_choice = Some(ToolChoice::Tool("get_weather".into()));

    // The model's reply carries the call. Send the reply back unchanged, with
    // the call's result in a user message.
    let reply = client.chat(request.clone()).await?.message;
    let results: Vec<ContentPart> = reply
        .content
        .tool_uses()
        .map(|call| {
            println!("{}({})", call.name, call.args);
            let city = call.args["city"].as_str().unwrap_or("that city");
            let forecast = format!("Sunny and 24°C in {city}.");
            ContentPart::ToolResult(ToolResult::ok(call.id.clone(), Content::text(forecast)))
        })
        .collect();

    let mut request =
        request.with_message(reply).with_message(Message::user(Content::Parts(results)));
    request.tool_choice = None;
    let answer = client.chat(request).await?;
    println!("{}", answer.message.content.as_text());
    Ok(())
}
