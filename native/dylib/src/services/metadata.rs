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
    let Some(section) = sections.next() else {
        return Ok(vec![]);
    };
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
    let mut contracts = Vec::new();
    while !bytes.is_empty() {
        let mut shape = Shape {
            key: field(&mut bytes)?.into(),
            version: field(&mut bytes)?.into(),
            methods: Default::default(),
            signatures: Default::default(),
        };
        if contracts.len() >= 1024 {
            return Err("image exceeds 1024 service contracts".into());
        }
        if shape.key.is_empty() || shape.version.is_empty() {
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
    Ok(contracts)
}

#[test]
fn reject_truncated_duplicate_and_oversized_methods() {
    let head = "example.echo\0v1\0";
    let method = "send\0\x31\0String -> Result<String>\0";
    assert!(parse(&format!("{head}{method}")).is_err());
    assert!(parse(&format!("{head}{method}{method}\0")).is_err());
    assert!(parse(&format!("{head}send\0{}\0sig\0\0", 256)).is_err());
}

#[test]
fn count_all_retained_contracts() {
    let record = "unused\0v1\0\0";
    assert_eq!(parse(&record.repeat(1024)).unwrap().len(), 1024);
    assert!(parse(&record.repeat(1025)).is_err());
}
