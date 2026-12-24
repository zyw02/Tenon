//! Plugin author code. The input is a fixed local sample from the test suite.
mod fixture;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf, process::Command};
use text_tool_sdk::{Adapter, Cancellation, Result, Tasks, TextTool};

const VERSION: &str = if cfg!(feature = "v2") { "v2" } else { "v1" };
struct Mixed(PathBuf);

#[derive(Serialize)]
struct Denied {
    rule: &'static str,
    limit: u64,
}

#[derive(Serialize, Deserialize)]
struct Score {
    tool: String,
    lines: u64,
    score: u64,
    hook: Option<String>,
}

impl TextTool for Mixed {
    type Config = PathBuf;
    type Denial = Denied;
    type Output = Score;
    const ID: &'static str = "mixed";
    const NAME: &'static str = "echo";
    const DESCRIPTION: &'static str = "Count lines in the local sample";

    fn start(root: PathBuf, tasks: &mut Tasks) -> Result<Self> {
        fixture::watch(&root, tasks)?;
        Ok(Self(root.join("sample.txt")))
    }
    fn guard(&self, _text: &str) -> Result<Option<Denied>> {
        let limit = if VERSION == "v1" { 16 } else { 8 };
        Ok((fs::metadata(&self.0)?.len() > limit).then_some(Denied {
            rule: VERSION,
            limit,
        }))
    }
    fn execute(&mut self, _text: &str, cancel: Cancellation<'_>) -> Result<Score> {
        let file = fs::File::open(&self.0)?;
        fixture::pause(self.0.parent().unwrap(), cancel)?;
        let out = Command::new("/usr/bin/wc").arg("-l").stdin(file).output()?;
        if !out.status.success() {
            return Err("line count failed".into());
        }
        let lines: u64 = std::str::from_utf8(&out.stdout)?.trim().parse()?;
        let score = lines * if VERSION == "v1" { 2 } else { 3 };
        Ok(Score {
            tool: VERSION.into(),
            lines,
            score,
            hook: None,
        })
    }
    fn after(&self, out: &mut Score) -> Result<()> {
        if out.tool != VERSION {
            return Err("tool and hook disagree".into());
        }
        out.hook = Some(VERSION.into());
        Ok(())
    }
}

text_tool_sdk::export!(Adapter<Mixed>);

#[cfg(test)]
#[path = "adapter/testkit.rs"]
mod testkit;
#[cfg(test)]
mod tests;
