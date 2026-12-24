use super::*;
use std::{
    fs,
    path::{Path, PathBuf},
};

const BUNDLED: [&str; 4] = ["office", "office-docx", "office-pptx", "office-xlsx"];

pub struct Tool {
    root: PathBuf,
    catalog: Vec<(&'static str, String, bool)>,
}
fn read(dir: &Path) -> Result<(String, String)> {
    let file = fs::read_to_string(dir.join("SKILL.md")).map_err(message)?;
    let (meta, body) = file
        .strip_prefix("---\n")
        .ok_or("missing header")?
        .split_once("\n---\n")
        .ok_or("missing header end")?;
    let value: serde_yaml::Value = serde_yaml::from_str(meta).map_err(message)?;
    let description = value["description"].as_str().ok_or("no description")?;
    if description.is_empty() {
        return Err("empty description".into());
    }
    Ok((description.to_owned(), body.trim().to_owned()))
}
impl Tool {
    pub fn open(cfg: Value) -> Result<Self> {
        Ok(Self {
            root: cfg["assets"].as_str().ok_or("missing assets")?.into(),
            catalog: vec![],
        })
    }
    pub fn check(&self, args: &Value) -> Result<()> {
        // Only the top-level skill is in this comparison. No Python scripts run.
        if args["name"] != "office" {
            return Err("unknown skill".into());
        }
        Ok(())
    }
    pub fn execute(&mut self, args: &Value) -> Result<Value> {
        let name = args["name"].as_str().ok_or("invalid skill")?;
        if name.is_empty() || !name.bytes().all(|x| x.is_ascii_lowercase() || x == b'-') {
            return Err("invalid skill name".into());
        }
        if self.catalog.is_empty() {
            for skill in BUNDLED {
                let (desc, _) = read(&self.root.join(skill))?;
                self.catalog.push((skill, desc, true));
            }
        }
        let found = self
            .catalog
            .iter()
            .find(|s| s.0 == name)
            .ok_or("missing skill")?;
        if !found.2 {
            return Err("skill not invocable".into());
        }
        let dir = self.root.join(found.0);
        let (_, content) = read(&dir)?;
        Ok(json!({
            "name": name, "provider": "dsh-office",
            "resourceBase": {"kind":"directory","path":dir},
            "content": content
        }))
    }
}
