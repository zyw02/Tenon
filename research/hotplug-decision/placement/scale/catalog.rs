// Shared declarations compiled into the host and each test library.
use serde_json::{Value, json};

pub fn tool_name(i: usize) -> String {
    if i == 1 {
        String::from("echo")
    } else {
        format!("echo{i}")
    }
}

pub fn tools(first: usize) -> Vec<Value> {
    ["Uppercase", "Reverse", "Count characters", "Lowercase"]
        .iter()
        .enumerate()
        .map(|(offset, description)| {
            json!({
                "name": tool_name(first + offset),
                "description": description,
                "input_schema": {"type":"object", "properties":{"text":{"type":"string"}}}
            })
        })
        .collect()
}
