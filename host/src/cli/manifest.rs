//! A reviewed digest covers the .so and an ELF section binding its complete
//! declaration. Never run the submitted library during check or installation.
use super::{
    compiler,
    files::{self, canonical, regular},
};
use object::{
    Object, ObjectSection,
    read::{ReadCache, elf::ElfFile64},
};
use plugin_host::Result;
use ring::digest::{self, SHA256};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::{env, fmt, fs, io::Read, path::Path, process::Command};

const TAG: &[u8] = b"\0plugin.manifest.sha256.v1\0";
const SECTION: &str = ".plugin.manifest";
const LIMIT: u64 = 4 * 1024 * 1024;

// Refuse ambiguous documents even when duplicate names occur in nested
// declarations. A normal serde_json::Value silently keeps the last value.
struct Strict(Value);
impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Unique;
        impl<'de> Visitor<'de> for Unique {
            type Value = Strict;
            fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt.write_str("unambiguous manifest JSON")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Strict, M::Error> {
                let mut out = Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if out.contains_key(&key) {
                        return Err(de::Error::custom("duplicate JSON field"));
                    }
                    out.insert(key, map.next_value::<Strict>()?.0);
                }
                Ok(Strict(Value::Object(out)))
            }
            fn visit_seq<S: SeqAccess<'de>>(
                self,
                mut seq: S,
            ) -> std::result::Result<Strict, S::Error> {
                let mut out = Vec::new();
                while let Some(value) = seq.next_element::<Strict>()? {
                    out.push(value.0);
                }
                Ok(Strict(Value::Array(out)))
            }
            fn visit_str<E>(self, value: &str) -> std::result::Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_bool<E>(self, value: bool) -> std::result::Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_u64<E>(self, value: u64) -> std::result::Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_i64<E>(self, value: i64) -> std::result::Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_f64<E>(self, value: f64) -> std::result::Result<Strict, E> {
                Ok(Strict(value.into()))
            }
            fn visit_unit<E>(self) -> std::result::Result<Strict, E> {
                Ok(Strict(Value::Null))
            }
        }
        d.deserialize_any(Unique)
    }
}

pub(super) fn read(path: &Path) -> Result<Value> {
    let mut bytes = Vec::new();
    regular(path)?.take(LIMIT + 1).read_to_end(&mut bytes)?;
    parse(&bytes)
}

pub(super) fn parse(bytes: &[u8]) -> Result<Value> {
    if bytes.len() as u64 > LIMIT {
        return Err("manifest too large".into());
    }
    Ok(serde_json::from_slice::<Strict>(bytes)?.0)
}

/// Compute before adding dylib.sha256, or after removing exactly that key.
pub(super) fn binding(doc: &Value) -> Result<Vec<u8>> {
    let digest = digest::digest(&SHA256, &canonical(doc)?);
    Ok([TAG, digest.as_ref()].concat())
}

pub(super) fn verify(image: &Path, binding: &[u8]) -> Result<()> {
    let file = regular(image)?;
    let data = ReadCache::new(&file);
    let elf =
        ElfFile64::<object::LittleEndian, _>::parse(&data).map_err(|_| "invalid plugin ELF")?;
    let mut matching = elf.sections().filter(|s| s.name().ok() == Some(SECTION));
    let section = matching.next().ok_or("plugin.json binding mismatch")?;
    if matching.next().is_some()
        || section.size() != binding.len() as u64
        || section.data().ok() != Some(binding)
    {
        return Err("plugin.json binding mismatch".into());
    }
    Ok(())
}

pub(super) fn bind(image: &Path, doc: &Value) -> Result<String> {
    let root = image.parent().unwrap();
    let record = binding(doc)?;
    let note = root.join("manifest.digest");
    fs::write(&note, &record)?;
    let bound = root.join("image.with-manifest");
    let llvm = compiler::compiler_dir("target-libdir")?
        .parent()
        .ok_or("missing toolchain")?
        .join("bin/rust-objcopy");
    let mut cmd = if llvm.is_file() {
        let mut cmd = Command::new(llvm);
        let mut paths = vec![compiler::compiler_dir("sysroot")?.join("lib")];
        if let Some(value) = env::var_os("LD_LIBRARY_PATH") {
            paths.extend(env::split_paths(&value));
        }
        cmd.env("LD_LIBRARY_PATH", env::join_paths(paths)?);
        cmd
    } else if Command::new("llvm-objcopy")
        .arg("--version")
        .output()
        .is_ok()
    {
        Command::new("llvm-objcopy")
    } else {
        Command::new("objcopy")
    };
    compiler::run(
        cmd.arg("--add-section")
            .arg(format!("{SECTION}={}", note.display()))
            .arg(image)
            .arg(&bound),
    )?;
    fs::rename(bound, image)?;
    fs::remove_file(note)?;
    verify(image, &record)?;
    files::sha(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_nested_aliases() {
        assert!(serde_json::from_str::<Strict>(r#"{"items":[{"id":1,"i\u0064":2}]}"#).is_err());
    }
}
