use super::*;
use std::{path::PathBuf, process::Command};

pub struct Tool {
    root: PathBuf,
    rg: PathBuf,
}
impl Tool {
    pub fn open(cfg: Value) -> Result<Self> {
        Ok(Self {
            root: cfg["docs"].as_str().ok_or("missing root")?.into(),
            rg: cfg["rg"].as_str().ok_or("missing packaged rg")?.into(),
        })
    }
    pub fn check(&self, args: &Value) -> Result<()> {
        if args["path"] != "." || args["include"] != "*.md" {
            return Err("outside fixture".into());
        }
        Ok(())
    }
    pub fn execute(&self, args: &Value) -> Result<Value> {
        let pattern = args["pattern"].as_str().ok_or("missing pattern")?;
        if pattern.is_empty() {
            return Err("empty pattern".into());
        }
        let result = Command::new(&self.rg)
            .current_dir(&self.root)
            .args([
                "--no-config",
                "--json",
                &format!("--regexp={pattern}"),
                "--glob=*.md",
                "--",
                ".",
            ])
            .output()
            .map_err(message)?;
        if !matches!(result.status.code(), Some(0 | 1)) {
            return Err("search failed".into());
        }
        let mut matches = Vec::new();
        for row in std::str::from_utf8(&result.stdout)
            .map_err(message)?
            .lines()
        {
            let doc: Value = serde_json::from_str(row).map_err(message)?;
            if doc["type"] == "match" {
                let item = &doc["data"];
                let path = item["path"]["text"].as_str().ok_or("path")?;
                let line_no = item["line_number"].as_u64().ok_or("line number")?;
                let line = item["lines"]["text"]
                    .as_str()
                    .ok_or("expected UTF-8 line")?;
                let line = line
                    .strip_suffix("\r\n")
                    .or_else(|| line.strip_suffix('\n'))
                    .unwrap_or(line);
                matches.push(json!({"path":path,"lineNumber":line_no,"line":line}));
            }
        }
        Ok(json!({"matches": matches}))
    }
}
