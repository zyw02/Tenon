mod support;
use kernel::{KernelBuilder, Target};
use object::{Object, ObjectSection, read::elf::ElfFile64};
use plugin_dylib_host::{Host, Tool};
use std::{fs, path::Path};
use support::*;

#[cfg(feature = "services")]
#[test]
fn direct_rustc_keeps_unused_contracts_with_linker_gc() {
    use object::{SectionFlags, elf::SHF_GNU_RETAIN};
    use plugin_dylib_host::services::check_image;

    let lab = Lab::new();
    let source = lab.0.join("unused.rs");
    let compile = |count| {
        let methods: String = (0..count)
            .map(|i| format!("async fn read{i}(&self) -> Result<()>;\n"))
            .collect();
        fs::write(
            &source,
            format!(
                r#"#![allow(dead_code)]
                extern crate plugin_abi as plugin_sdk;
                use plugin_sdk::prelude::*;
                mod unused {{
                    use super::*;
                    #[service(key = "cache", version = "1.0", wire)]
                    pub trait Cache {{ #[method(affinity)] {methods} }}
                    #[accessor(key = "flag", version = "2.0", value = bool)]
                    pub struct Flag;
                }}
                macro_rules! clients {{
                    ($($scope:ident => $key:literal),*) => {{
                        $(fn $scope() {{
                            #[service(key = $key, version = "1.0", wire)]
                            trait Local {{ async fn ping(&self) -> Result<()>; }}
                        }})*
                    }};
                }}
                clients!(left => "local.left", right => "local.right");
                #[plugin(name = "unused")]
                pub fn apply(_ctx: &mut Ctx<'_, Setup>) -> StartResult {{ Ok(()) }}"#
            ),
        )
        .unwrap();
        let (path, mut cmd) = lab.compiler(source.to_str().unwrap(), &format!("gc-{count}"));
        let output = cmd
            .args(["-Ccodegen-units=16", "-Clink-arg=-Wl,--gc-sections"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        check_image(&path)
    };
    let mut records = compile(1).unwrap();
    records.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(records.len(), 4);
    assert_eq!(records[0].key, "cache");
    assert_eq!(records[0].methods["read0"], 0);
    assert_eq!(records[0].affinity.iter().collect::<Vec<_>>(), ["read0"]);
    assert!(records[1..].iter().all(|s| s.affinity.is_empty()));
    assert_eq!(records[1].key, "flag");
    assert_eq!(records[1].methods["get"], 0);
    assert_eq!(records[2].key, "local.left");
    assert_eq!(records[3].key, "local.right");
    for record in &records[2..] {
        assert_eq!(record.methods["ping"], 0);
    }

    // Check each input section before the linker coalesces them.
    let (obj, mut cmd) = lab.compiler(source.to_str().unwrap(), "gc-object");
    assert!(
        cmd.args(["--emit=obj", "-Ccodegen-units=1"])
            .status()
            .unwrap()
            .success()
    );
    let bytes = fs::read(obj).unwrap();
    let elf = ElfFile64::<object::LittleEndian, _>::parse(&bytes[..]).unwrap();
    let mut retained = Vec::new();
    for section in elf
        .sections()
        .filter(|s| s.name().ok() == Some(".aios.contracts"))
    {
        assert!(matches!(section.flags(),
            SectionFlags::Elf { sh_flags } if sh_flags & u64::from(SHF_GNU_RETAIN) != 0));
        retained.extend_from_slice(section.data().unwrap());
    }
    for record in &records {
        assert!(
            retained
                .split(|b| *b == 0)
                .any(|field| field == record.key.as_bytes())
        );
    }
    assert!(matches!(compile(129), Err(e) if e.to_string().contains("cache exceeds 128 methods")));
}

fn rejected(path: &Path, needle: &str) {
    let (k, h) = host("preflight", true);
    let err = k
        .set_target(SCOPE, Target::new(&[selection("preflight", path, "")]))
        .unwrap_err();
    assert!(format!("{err:?}").contains(needle), "{err:?}");
    collect(&k);
    let status = h.report();
    assert!(
        status.live.is_empty() && status.unmapped == 0 && status.bytes == 0,
        "{status:?}"
    );
    assert!(k.service_named::<Tool>(SCOPE, "preflight").is_none());
}

#[cfg(feature = "services")]
#[tokio::test]
async fn service_start_and_replacement_require_contracts_before_mapping() {
    use plugin_dylib_host::services::{Contracts, Description, check_image};
    use plugin_sdk::host;

    let lab = Lab::new();
    let good = lab.build("typed.rs", "v1");
    rejected(&good, "cannot bind a service image as a text tool");
    let bad = lab.0.join("missing.so");
    let mut bytes = fs::read(&good).unwrap();
    let name = b".aios.contracts\0";
    let offset = bytes.windows(name.len()).position(|s| s == name).unwrap();
    bytes[offset] = b'_';
    fs::write(&bad, bytes).unwrap();
    // Approve the modified digest directly, without going through the CLI.
    let mut spec = Description::new("text-provider");
    spec.provide = check_image(&good).unwrap();
    let contracts = Contracts::new().with_incremental_services();
    let h = Host::new(BUDGET, 4, WAIT).unwrap();
    let mut builder = host::builder();
    let slot = contracts
        .resolve("text-provider", spec)
        .unwrap()
        .register(&mut builder, &h)
        .unwrap();
    let k = builder.build();
    let broken = slot.select(SCOPE, artifact(&bad, ""));
    let error = k
        .set_target(SCOPE, Target::new(&[broken.selection()]))
        .unwrap_err();
    assert!(format!("{error:?}").contains("missing service contract section"));
    assert_eq!((h.report().bytes, h.report().unmapped), (0, 0));
    let live = slot.select(SCOPE, artifact(&good, ""));
    k.set_target(SCOPE, Target::new(&[live.selection()]))
        .unwrap();
    let before = h.report();
    let error = live.replace(artifact(&bad, "")).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("missing service contract section")
    );
    let after = h.report();
    assert_eq!((after.bytes, after.unmapped), (before.bytes, 0));
    assert_eq!(after.live[0].inode, before.live[0].inode);
    assert_eq!(
        contracts
            .call(&k, SCOPE, "text", "readValue", 1.into())
            .await
            .unwrap(),
        "v1-1"
    );
    unload(&k, &h);
}

#[test]
fn refuses_sticky_images_wrong_sdk_and_replaced_bytes_before_execution() {
    let lab = Lab::new();
    let (sticky, mut cmd) = lab.compiler("echo.rs", "nodelete");
    assert!(
        cmd.arg("-Clink-arg=-Wl,-z,nodelete")
            .status()
            .unwrap()
            .success()
    );
    rejected(&sticky, "NODELETE");
    let path = lab.build("echo.rs", "fingerprint");
    let approved = selection("preflight", &path, "");
    let mut bytes = fs::read(&path).unwrap();
    let obj = ElfFile64::<object::LittleEndian, _>::parse(bytes.as_slice()).unwrap();
    assert!(obj.section_by_name(".rustc").is_some());
    let (offset, len) = obj
        .section_by_name(".aios.rustabi")
        .unwrap()
        .file_range()
        .unwrap();
    assert_eq!(len, 64);
    bytes[offset as usize] ^= 1;
    fs::write(&path, bytes).unwrap();
    let (k, h) = host("preflight", true);
    let e = k.set_target(SCOPE, Target::new(&[approved])).unwrap_err();
    assert!(format!("{e:?}").contains("SHA-256 mismatch"), "{e:?}");
    assert!(h.report().live.is_empty());
    rejected(&path, "fingerprint mismatch");
}

#[test]
fn plugin_cannot_smuggle_a_borrow_or_closure_out_as_a_reply() {
    let lab = Lab::new();
    for (name, expected) in [
        ("borrow", "E0521"),
        ("callback", "E0308"),
        ("label", "E0308"),
    ] {
        let (_, mut cmd) = lab.compiler("bad.rs", name);
        let out = cmd
            .arg("--cfg")
            .arg(name)
            .arg("--error-format=short")
            .output()
            .unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(
            !out.status.success() && stderr.contains(expected),
            "{name}: {stderr}"
        );
    }
}

#[test]
fn per_plugin_and_total_budget_block_overlap_but_reuse_freed_space() {
    let lab = Lab::new();
    let v1 = lab.build("echo.rs", "alpha");
    let v2 = lab.build("echo.rs", "bravo");
    for (limit, count) in [(fs::metadata(&v1).unwrap().len(), 3), (BUDGET, 1)] {
        let h = Host::new(limit, count, WAIT).unwrap();
        let mut b = KernelBuilder::new();
        h.register(&mut b, "capacity", true).unwrap();
        let k = b.build();
        set(&k, "capacity", &v1, "");
        let e = k
            .set_target(SCOPE, Target::new(&[selection("capacity", &v2, "")]))
            .unwrap_err();
        assert!(format!("{e:?}").contains("budget exceeded"));
        assert_eq!(call(&k, "capacity", "ok"), "alpha:ok");
        unload(&k, &h);
        set(&k, "capacity", &v1, "");
        unload(&k, &h);
        assert_eq!(h.report().unmapped, 2);
    }
}

#[test]
fn rejected_hook_declaration_never_activates_background_work() {
    let lab = Lab::new();
    let v1 = lab.build("traced.rs", "wrong");
    let (k, h) = host("declared", false);
    let e = k
        .set_target(
            SCOPE,
            Target::new(&[selection("declared", &v1, lab.0.to_str().unwrap())]),
        )
        .unwrap_err();
    assert!(format!("{e:?}").contains("hook declaration mismatch"));
    collect(&k);
    assert!(!seen(&lab.0, "job-start"));
    assert_order(
        &lab.0,
        &[
            "start",
            "job-drop",
            "hook-drop",
            "stop",
            "plugin-drop",
            "owner-tls",
        ],
    );
    assert_eq!(h.report().unmapped, 1);
}
