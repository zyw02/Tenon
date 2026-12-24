use super::*;
use std::{fs, path::PathBuf};

pub struct Tool {
    root: PathBuf,
    names: Vec<String>,
}

impl Tool {
    pub fn open(cfg: Value) -> Result<Self> {
        Ok(Self {
            root: cfg["docs"].as_str().ok_or("missing root")?.into(),
            names: serde_json::from_value(cfg["files"].clone()).map_err(message)?,
        })
    }
    pub fn check(&self, args: &Value) -> Result<()> {
        let file = args["file_path"].as_str().ok_or("missing path")?;
        if !self.names.iter().any(|f| f == file) {
            return Err("outside fixture".into());
        }
        Ok(())
    }
    pub fn execute(&self, args: &Value) -> Result<Value> {
        let path = args["file_path"].as_str().ok_or("invalid path")?;
        let offset = args["offset"].as_u64().ok_or("invalid offset")? as usize;
        let limit = args["limit"].as_u64().ok_or("invalid limit")? as usize;
        if path.trim().is_empty() || offset == 0 || !(1..=2000).contains(&limit) {
            return Err("invalid file window".into());
        }
        let path = self.root.join(path).canonicalize().map_err(message)?;
        let info = fs::metadata(&path).map_err(message)?;
        if !path.starts_with(&self.root) || !info.is_file() || info.len() >= 10 * 1024 * 1024 {
            return Err("outside fixture".into());
        }
        let data = fs::read_to_string(&path).map_err(message)?;
        let mut total = 0;
        let mut bytes = 0;
        let mut lines = Vec::new();
        for line in data.lines() {
            total += 1;
            if total < offset || lines.len() >= limit || bytes > 51200 {
                continue;
            }
            let raw = line.strip_suffix('\r').unwrap_or(line);
            let mut shortened;
            let text = if raw.encode_utf16().count() > 2000 {
                let units: Vec<_> = raw.encode_utf16().take(2000).collect();
                shortened = String::from_utf16_lossy(&units);
                shortened.push_str("... (line truncated to 2000 chars)");
                shortened.as_str()
            } else {
                raw
            };
            bytes += text.len() + usize::from(!lines.is_empty());
            if bytes <= 51200 {
                lines.push(json!({"number": total, "text": text}));
            }
        }
        if offset > total && !(total == 0 && offset == 1) {
            return Err("offset beyond end".into());
        }
        Ok(json!({"path": path, "offset": offset, "lines": lines, "totalLines": total}))
    }
}
