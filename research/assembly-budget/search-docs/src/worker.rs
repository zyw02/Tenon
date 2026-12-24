mod search;
use search::Documents;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};

fn dispatch(docs: &Documents, frame: &Value) -> Result<Value, String> {
    let args = &frame["args"];
    match frame["method"].as_str() {
        Some("describe") => Ok(json!(["tool"])),
        Some("tool.list") => Ok(json!([{
            "name": "search_docs",
            "description": "Search local Markdown files. Return filename, line number and text.",
            "input_schema": {"type":"object","properties":{"text":{"type":"string"}},
                "required":["text"],"additionalProperties":false}
        }])),
        Some("tool.execute")
            if args["name"] == "search_docs"
                && args["arguments"].as_object().is_some_and(|o| o.len() == 1) =>
        {
            let term = args["arguments"]["text"].as_str().ok_or("invalid query")?;
            Ok(json!({"failed":false,"data":docs.search(term)?}))
        }
        Some("shutdown") => Ok(Value::Null),
        _ => Err("unsupported".into()),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let docs = Documents::open(&std::env::args().nth(1).ok_or("missing document root")?)?;
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let frame: Value = serde_json::from_str(&line?)?;
        let reply = match dispatch(&docs, &frame) {
            Ok(value) => json!({"v":1,"id":frame["id"],"value":value}),
            Err(error) => json!({"v":1,"id":frame["id"],"error":error}),
        };
        writeln!(out, "{reply}")?;
        out.flush()?;
        if frame["method"] == "shutdown" {
            break;
        }
    }
    Ok(())
}
