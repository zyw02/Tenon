//! Match all ASCII query words in a skill's name and short description.
use plugin_abi::{Context, Plugin, Reply, Request, Result};
use std::fs;

struct Catalog(Vec<(String, String)>);

impl Plugin for Catalog {
    fn start(_: &mut Context<'_>, config: String) -> Result<Self> {
        let input = fs::read_to_string(config).map_err(|e| e.to_string())?;
        let mut catalog = Vec::new();
        for row in input.lines() {
            let (name, desc) = row.split_once('\t').ok_or("invalid catalog")?;
            catalog.push((
                name.to_owned(),
                format!("{name} {desc}").to_ascii_lowercase(),
            ));
        }
        Ok(Self(catalog))
    }

    async fn call(&mut self, request: Request) -> Result<Reply> {
        let query = request.text.to_ascii_lowercase();
        let words: Vec<_> = query.split_ascii_whitespace().collect();
        if words.is_empty() {
            return Err("missing terms".into());
        }
        let mut result = String::new();
        for (name, search) in &self.0 {
            if words.iter().all(|word| search.contains(*word)) {
                result.push_str(name);
                result.push('\n');
            }
        }
        Ok(Reply {
            call_id: request.call_id,
            text: result,
        })
    }
}
plugin_abi::export!(Catalog);
