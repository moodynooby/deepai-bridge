//! SSE -> single chat.completion aggregation (port of transport.py `_agg_sse`).

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub fn aggregate(raw: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let mut ids: Vec<String> = Vec::new();
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut calls: BTreeMap<i64, Value> = BTreeMap::new();
    let mut model: Option<Value> = None;
    let mut created: Option<Value> = None;
    let mut finish: Option<Value> = None;
    let mut usage: Option<Value> = None;

    for line in text.lines() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(payload) = line.trim().strip_prefix("data:") else { continue };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else { continue };
        if chunk.get("id").and_then(|v| v.as_str()).is_some() {
            ids.push(chunk["id"].as_str().unwrap().to_string());
        }
        if chunk.get("model").is_some() {
            model = chunk.get("model").cloned();
        }
        if chunk.get("created").is_some() {
            created = chunk.get("created").cloned();
        }
        if chunk.get("usage").is_some_and(|u| !u.is_null()) {
            usage = chunk.get("usage").cloned();
        }
        for choice in chunk.get("choices").and_then(|c| c.as_array()).into_iter().flatten() {
            let delta = choice.get("delta").cloned().unwrap_or(Value::Null);
            if let Some(c) = delta.get("content").and_then(|v| v.as_str()) {
                content.push_str(c);
            }
            if let Some(r) = delta.get("reasoning_content").and_then(|v| v.as_str()) {
                reasoning.push_str(r);
            }
            for call in delta.get("tool_calls").and_then(|t| t.as_array()).into_iter().flatten() {
                let idx = call.get("index").and_then(|v| v.as_i64()).unwrap_or(0);
                let slot = calls.entry(idx).or_insert_with(|| {
                    json!({"id": null, "type": "function",
                           "function": {"name": "", "arguments": ""}})
                });
                if let Some(id) = call.get("id").and_then(|v| v.as_str()) {
                    slot["id"] = json!(id);
                }
                let name = call.pointer("/function/name").and_then(|v| v.as_str()).unwrap_or("");
                let args = call.pointer("/function/arguments").and_then(|v| v.as_str()).unwrap_or("");
                slot["function"]["name"] = json!(format!("{}{}", slot["function"]["name"].as_str().unwrap_or(""), name));
                slot["function"]["arguments"] = json!(format!("{}{}", slot["function"]["arguments"].as_str().unwrap_or(""), args));
            }
            if choice.get("finish_reason").is_some_and(|f| !f.is_null()) {
                finish = choice.get("finish_reason").cloned();
            }
        }
    }

    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    message.insert("content".into(), if content.is_empty() { Value::Null } else { json!(content) });
    if !reasoning.is_empty() {
        message.insert("reasoning_content".into(), json!(reasoning));
    }
    if !calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(calls.into_values().collect()));
    }
    let mut out = Map::new();
    out.insert("id".into(), json!(ids.first().map(|s| s.as_str()).unwrap_or("chatcmpl-local")));
    out.insert("object".into(), json!("chat.completion"));
    out.insert("created".into(), created.unwrap_or_else(|| json!(0)));
    out.insert("model".into(), model.unwrap_or(Value::Null));
    out.insert(
        "choices".into(),
        json!([{"index": 0, "message": Value::Object(message),
               "finish_reason": finish.unwrap_or_else(|| json!("stop"))}]),
    );
    if let Some(u) = usage {
        out.insert("usage".into(), u);
    }
    serde_json::to_vec(&Value::Object(out)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_content_and_tool_calls() {
        let chunks = [
            json!({"id":"gen-1","model":"m","created":5,"choices":[{"delta":{"role":"assistant","content":""}}]}),
            json!({"choices":[{"delta":{"content":"Hel"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"get_","arguments":""}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"weather","arguments":"{\"ci"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ty\":\"Paris\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"total_tokens":9}}),
        ];
        let mut raw = String::from(": keep-alive\n\n");
        for c in &chunks {
            raw.push_str(&format!("data: {c}\n\n"));
        }
        raw.push_str("data: [DONE]\n");
        let raw = raw.as_bytes();
        let v: Value = serde_json::from_slice(&aggregate(raw)).unwrap();
        assert_eq!(v["id"], "gen-1");
        assert_eq!(v["choices"][0]["message"]["content"], "Hel");
        let tc = &v["choices"][0]["message"]["tool_calls"][0];
        assert_eq!(tc["id"], "call_1");
        assert_eq!(tc["function"]["name"], "get_weather");
        assert_eq!(tc["function"]["arguments"], "{\"city\":\"Paris\"}");
        assert_eq!(v["choices"][0]["finish_reason"], "tool_calls");
        assert_eq!(v["usage"]["total_tokens"], 9);
    }
}
