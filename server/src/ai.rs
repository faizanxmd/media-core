//! The AI (DeepSeek): reads what people write, and knows films by their description.

use crate::web;
use shared::json::Value;

const CHAT: &str = "https://api.deepseek.com/chat/completions";
const MODEL: &str = "deepseek-flash";

pub struct Ai {
    key: String,
    chat: String,
}

impl Ai {
    /// `chat`: another address to ask at, for tests.
    pub fn new(key: String, chat: Option<String>) -> Ai {
        let chat = chat.unwrap_or_else(|| CHAT.into());
        Ai { key, chat }
    }

    /// Gives the AI its instructions and one text to work on; it answers with JSON of at most
    /// `length` tokens. The text is all it learns.
    pub fn ask(
        &self,
        instructions: &str,
        text: &str,
        length: i64,
        secs: u32,
    ) -> Result<Value, String> {
        let says = |who: &str, what: &str| {
            let mut o = Value::obj();
            o.push("role", who);
            o.push("content", what);
            o
        };
        let kind = |k: &str| {
            let mut o = Value::obj();
            o.push("type", k);
            o
        };
        let mut body = Value::obj();
        body.push("model", MODEL);
        body.push("thinking", kind("disabled"));
        body.push("max_tokens", length);
        body.push("temperature", 0.0);
        body.push("response_format", kind("json_object"));
        let messages = vec![says("system", instructions), says("user", text)];
        body.push("messages", messages);
        let reply = web::ask(&self.chat)
            .key(&self.key)
            .send(&body)
            .within(secs)
            .json()?;
        let said = reply
            .get("choices")
            .and_then(|c| c.arr().first())
            .and_then(|c| c.get("message"))
            .map_or("", |m| m.s("content"));
        web::read_json(without_fence(said).as_bytes())
    }
}

/// The JSON in a reply, which may come wrapped as a block of code.
fn without_fence(said: &str) -> &str {
    let said = said.trim();
    let inside = said.strip_prefix("```json").or(said.strip_prefix("```"));
    let Some(inside) = inside else { return said };
    inside.trim_end().trim_end_matches("```").trim()
}
