//! INV-P1: whatever a results archive holds, unpacking it writes nothing
//! outside `outputs/` and leaves no link there that resolves outside it.
//! See docs/invariants-and-state-machines.md.

use crate::run_files;
use crate::testing::TestEnv;
use proptest::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

const PARTS: [&str; 5] = ["a", "b", "c", ".", "outside"];
const TARGETS: [&str; 9] = [
    ".",
    "..",
    "a",
    "b/x",
    "../..",
    "a/../..",
    "/tmp",
    "../outside",
    "x",
];

#[derive(Debug, Clone)]
enum Kind {
    File,
    Dir,
    Link(&'static str),
}

/// Mostly names under `outputs/`, as a real archive's are; now and then
/// one outside it or with a `..` in it, which must be refused.
fn name() -> impl Strategy<Value = String> {
    let part = prop_oneof![29 => prop::sample::select(&PARTS[..]), 1 => Just("..")];
    let top = prop_oneof![29 => Just("outputs"), 1 => Just("elsewhere")];
    (top, prop::collection::vec(part, 0..4)).prop_map(|(top, parts)| {
        std::iter::once(top)
            .chain(parts)
            .collect::<Vec<_>>()
            .join("/")
    })
}

fn entry() -> impl Strategy<Value = (String, Kind)> {
    let kind = prop_oneof![
        Just(Kind::File),
        Just(Kind::Dir),
        prop::sample::select(&TARGETS[..]).prop_map(Kind::Link),
    ];
    (name(), kind)
}

/// Write the archive byte for byte, so names with `..` reach `unpack`
/// as an attacker's archive would carry them.
fn archive(path: &Path, entries: &[(String, Kind)]) {
    let mut tar = tar::Builder::new(fs::File::create(path).unwrap());
    for (name, kind) in entries {
        let mut header = tar::Header::new_old();
        let raw = header.as_old_mut();
        raw.name[..name.len()].copy_from_slice(name.as_bytes());
        let data: &[u8] = match kind {
            Kind::File => b"data",
            _ => b"",
        };
        match kind {
            Kind::File => header.set_entry_type(tar::EntryType::Regular),
            Kind::Dir => header.set_entry_type(tar::EntryType::Directory),
            Kind::Link(target) => {
                header.set_entry_type(tar::EntryType::Symlink);
                header.as_old_mut().linkname[..target.len()].copy_from_slice(target.as_bytes());
            }
        }
        header.set_mode(0o755);
        header.set_size(data.len() as u64);
        header.set_cksum();
        tar.append(&header, data).unwrap();
    }
    tar.finish().unwrap();
}

/// Every path under `root`, not following links.
fn tree(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(dir) = todo.pop() {
        let Ok(read) = fs::read_dir(&dir) else {
            continue;
        };
        for item in read.flatten() {
            let path = item.path();
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                todo.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1_000))]

    #[test]
    fn unpacking_never_writes_or_links_outside_the_outputs(
        entries in prop::collection::vec(entry(), 1..8),
    ) {
        let env = TestEnv::new();
        let ctx = env.ctx().build();
        let base = env.root.join("box");
        let dest = base.join("run");
        fs::create_dir_all(base.join("outside")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        let path = env.root.join("results.tar");
        archive(&path, &entries);
        let before: Vec<_> = tree(&base)
            .into_iter()
            .filter(|p| !p.starts_with(dest.join("outputs")))
            .collect();
        // Refusing the whole archive is allowed; escaping is not.
        let _ = run_files::unpack(&ctx, &path, &dest, Path::new("outputs"));
        let after: Vec<_> = tree(&base)
            .into_iter()
            .filter(|p| !p.starts_with(dest.join("outputs")))
            .collect();
        let added: Vec<_> = after.iter().filter(|p| !before.contains(p)).collect();
        prop_assert!(
            added.iter().all(|p| *p == &dest.join("outputs")),
            "written outside outputs: {:?}", added
        );
        let inside = fs::canonicalize(dest.join("outputs")).ok();
        for p in tree(&dest) {
            if let (Some(inside), Ok(real)) = (&inside, fs::canonicalize(&p)) {
                prop_assert!(real.starts_with(inside), "{} resolves to {}", p.display(), real.display());
            }
        }
    }
}
