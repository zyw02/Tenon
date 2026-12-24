//! Search an operator-supplied, fixed snapshot of Markdown documents.
//! The caller only supplies a literal search term, never a path.
use std::{fmt::Write, fs, path::PathBuf};

pub struct Documents(Vec<(String, PathBuf)>);

impl Documents {
    pub fn open(root: &str) -> Result<Self, String> {
        let mut files = Vec::new();
        for entry in fs::read_dir(root).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF8 filename")?;
            if name.ends_with(".md") && entry.file_type().map_err(|e| e.to_string())?.is_file() {
                files.push((name, entry.path()));
            }
        }
        if files.is_empty() {
            return Err("no documents".into());
        }
        files.sort_unstable();
        Ok(Self(files))
    }

    pub fn search(&self, term: &str) -> Result<String, String> {
        if term.is_empty() || term.contains(['\r', '\n']) {
            return Err("expected a single nonempty search term".into());
        }
        let mut output = String::new();
        for (name, path) in &self.0 {
            let content = fs::read_to_string(path).map_err(|e| e.to_string())?;
            for (i, line) in content.lines().enumerate() {
                if line.contains(term) {
                    writeln!(output, "{name}:{}:{line}", i + 1).map_err(|e| e.to_string())?;
                }
            }
        }
        Ok(output)
    }
}
