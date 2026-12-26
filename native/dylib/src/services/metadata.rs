//! Build and admission of SDK-generated service descriptions. No plugin code
//! runs at admission and the bytes confer no permissions.
use super::{Result, Shape};
use object::{
    Object, ObjectSection,
    read::{ReadCache, elf::ElfFile64},
};
use std::{fs::File, path::Path};

/// Keep contract records even when the linker collects unused sections.
pub const CONTRACT_LINKER_SCRIPT: &str =
    "SECTIONS { .aios.contracts : { KEEP(*(.aios.contracts)) } } INSERT AFTER .text;";

/// Read the private, digest-checked image before publishing an approval.
pub fn image_contracts(path: &Path) -> Result<Vec<Shape>> {
    file_contracts(&File::open(path)?)
}

pub(crate) fn file_contracts(file: &File) -> Result<Vec<Shape>> {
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
    parse(std::str::from_utf8(section.data()?)?)
}

fn parse(mut bytes: &str) -> Result<Vec<Shape>> {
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
            if versioned || version != "aios.v1" {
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
        };
        if contracts.len() >= 1024 {
            return Err("image exceeds 1024 service contracts".into());
        }
        if shape.version.is_empty() {
            return Err("invalid service contract record".into());
        }
        loop {
            let method = field(&mut bytes)?;
            if method.is_empty() {
                break;
            }
            let arity = field(&mut bytes)?.parse()?;
            if shape.methods.len() >= 128 {
                return Err(format!("service {} exceeds 128 methods", shape.key).into());
            }
            if shape.methods.insert(method.into(), arity).is_some() {
                return Err("duplicate service method".into());
            }
            shape
                .signatures
                .insert(method.into(), field(&mut bytes)?.into());
        }
        contracts.push(shape);
    }
    if !versioned {
        return Err("missing service contract version".into());
    }
    Ok(contracts)
}

#[cfg(test)]
const V1: &str = "\0aios.v1\0";

#[test]
fn require_one_supported_version_even_without_services() {
    let record = "unused\0v1\0\0";
    assert!(parse(V1).unwrap().is_empty());
    assert_eq!(parse(&format!("{record}{V1}")).unwrap().len(), 1);
    for bad in ["", record, "\0aios.v2\0", &V1.repeat(2)] {
        assert!(parse(bad).is_err());
    }
}

#[test]
fn reject_truncated_duplicate_and_oversized_methods() {
    let head = format!("{V1}example.echo\0v1\0");
    let method = "send\0\x31\0String -> Result<String>\0";
    assert!(parse(&format!("{head}{method}")).is_err());
    assert!(parse(&format!("{head}{method}{method}\0")).is_err());
    assert!(parse(&format!("{head}send\0{}\0sig\0\0", 256)).is_err());
}

#[test]
fn count_all_retained_contracts() {
    let section = |n| format!("{V1}{}", "unused\0v1\0\0".repeat(n));
    assert_eq!(parse(&section(1024)).unwrap().len(), 1024);
    assert!(parse(&section(1025)).is_err());
}
