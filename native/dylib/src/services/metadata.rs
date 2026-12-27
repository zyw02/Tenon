//! Build and admission of SDK-generated service descriptions. No plugin code
//! runs at admission and the bytes confer no permissions.
use super::{Result, Shape};
use object::{
    Object, ObjectSection,
    read::{ReadCache, elf::ElfFile64},
};
use std::{fs::File, path::Path};

/// Apply the loader's read-only checks before publishing a service image.
pub fn check_image(path: &Path) -> Result<Vec<Shape>> {
    let file = File::open(path)?;
    crate::image::preflight(&file, crate::image::Entry::Service)?;
    current_contracts(&file)
}

pub(crate) fn current_contracts(file: &File) -> Result<Vec<Shape>> {
    read(file, false)
}

/// Inspect metadata across SDK builds. Use [`check_image`] for admission.
pub fn read_contracts(file: &File) -> Result<Vec<Shape>> {
    read(file, true)
}

fn read(file: &File, allow_legacy: bool) -> Result<Vec<Shape>> {
    let data = ReadCache::new(file);
    let elf = ElfFile64::<object::LittleEndian, _>::parse(&data)?;
    let mut sections = elf
        .sections()
        .filter(|s| s.name().ok() == Some(".aios.contracts"));
    // The service SDK always emits a version record. A missing section
    // cannot be interpreted as a plugin with no contracts.
    let section = sections.next().ok_or("missing service contract section")?;
    if sections.next().is_some() || section.size() > 4 * 1024 * 1024 {
        return Err("invalid service contract section".into());
    }
    parse(std::str::from_utf8(section.data()?)?, allow_legacy)
}

// The linker can place the version record last. Parse one complete
// grammar, never infer a version from a substring in a signature. Only
// offline inspection permits v1, which has no admission information.
fn parse(bytes: &str, allow_legacy: bool) -> Result<Vec<Shape>> {
    let current = records(bytes, "aios.v2");
    if allow_legacy
        && current.is_err()
        && let Ok(legacy) = records(bytes, "aios.v1")
    {
        return Ok(legacy);
    }
    current
}

fn records(mut bytes: &str, format: &str) -> Result<Vec<Shape>> {
    fn field<'a>(bytes: &mut &'a str) -> Result<&'a str> {
        let (value, tail) = bytes.split_once('\0').ok_or("truncated service contract")?;
        *bytes = tail;
        Ok(value)
    }
    let mut versioned = false;
    let mut contracts = Vec::new();
    while !bytes.is_empty() {
        // The linker may place the entry point before or after any trait.
        let key = field(&mut bytes)?;
        let version = field(&mut bytes)?;
        if key.is_empty() {
            if versioned || version != format {
                return Err("invalid or duplicate service contract version".into());
            }
            versioned = true;
            continue;
        }
        let mut shape = Shape {
            key: key.into(),
            version: version.into(),
            methods: Default::default(),
            signatures: Default::default(),
            affinity: Default::default(),
        };
        if contracts.len() >= 1024 {
            return Err("image exceeds 1024 service contracts".into());
        }
        loop {
            let method = field(&mut bytes)?;
            if method.is_empty() {
                break;
            }
            let count = field(&mut bytes)?;
            let arity: u8 = count.parse()?;
            if arity.to_string() != count {
                return Err("invalid service method arity".into());
            }
            if shape.methods.len() >= 128 {
                return Err(format!("service {} exceeds 128 methods", shape.key).into());
            }
            if shape.methods.insert(method.into(), arity).is_some() {
                return Err("duplicate service method".into());
            }
            shape
                .signatures
                .insert(method.into(), field(&mut bytes)?.into());
            if format == "aios.v2" {
                match field(&mut bytes)? {
                    "ordinary" => {}
                    "affinity" => {
                        shape.affinity.insert(method.into());
                    }
                    _ => return Err("invalid service method admission".into()),
                }
            }
        }
        if key.contains('#')
            || key.chars().any(char::is_whitespace)
            || !super::incremental::valid_interface(&shape)
        {
            return Err(format!("invalid compiled service contract {key}").into());
        }
        contracts.push(shape);
    }
    if !versioned {
        return Err("missing service contract version".into());
    }
    Ok(contracts)
}

#[cfg(test)]
const V2: &str = "\0aios.v2\0";
#[cfg(test)]
const ECHO: &str = "example.echo\0\x31.0\0send\0\x31\0String -> Result<String>\0ordinary\0\0";

#[test]
fn require_one_supported_version_even_without_services() {
    assert!(current(V2).unwrap().is_empty());
    assert_eq!(current(&format!("{ECHO}{V2}")).unwrap().len(), 1);
    for bad in ["", ECHO, "\0aios.v3\0", &V2.repeat(2)] {
        assert!(current(bad).is_err());
    }
}

#[test]
fn reject_incomplete_or_invalid_service_records() {
    let head = format!("{V2}example.echo\0\x31.0\0");
    let method = "send\0\x31\0String -> Result<String>\0ordinary\0";
    assert!(current(&format!("{head}\0")).is_err());
    assert!(current(&format!("{head}send\0\x31\0 \0\0")).is_err());
    assert!(current(&format!("{head}send\0+1\0sig\0\0")).is_err());
    assert!(current(&format!("{V2}{}", ECHO.replace("1.0", "v1"))).is_err());
    assert!(current(&format!("{head}{method}")).is_err());
    assert!(current(&format!("{head}{method}{method}\0")).is_err());
    assert!(current(&format!("{head}send\0{}\0sig\0\0", 256)).is_err());
}

#[test]
fn count_all_retained_contracts() {
    let section = |n| format!("{V2}{}", ECHO.repeat(n));
    assert_eq!(current(&section(1024)).unwrap().len(), 1024);
    assert!(current(&section(1025)).is_err());
}

#[cfg(test)]
fn current(bytes: &str) -> Result<Vec<Shape>> {
    parse(bytes, false)
}

#[test]
fn preserve_affinity_and_never_admit_legacy_or_mixed_records() {
    let protected = ECHO.replace("ordinary", "affinity");
    let shapes = current(&format!("{ECHO}{protected}{V2}")).unwrap();
    assert!(shapes[0].affinity.is_empty());
    assert_eq!(shapes[1].affinity.iter().collect::<Vec<_>>(), ["send"]);
    let legacy = ECHO.replace("ordinary\0", "");
    let old = format!("{legacy}\0aios.v1\0");
    assert!(current(&old).is_err());
    assert_eq!(parse(&old, true).unwrap().len(), 1);
    for bad in [
        format!("{V2}{legacy}"),
        format!("\0aios.v1\0{protected}"),
        format!("{V2}{protected}\0aios.v1\0"),
        format!("{V2}{}", ECHO.replace("ordinary", "optional")),
    ] {
        assert!(parse(&bad, true).is_err(), "{bad:?}");
    }
}
