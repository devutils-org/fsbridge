//! Helpers shared by the multi-device tests (lab and committed fixtures).
#![allow(dead_code)]

use fsbridge_btrfs::{BtrfsFs, SubvolumeInfo};
use fsbridge_testkit::manifest::CompareOptions;
use std::collections::BTreeMap;

/// One line of `btrfs subvolume list -p -u -q`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedSubvol {
    pub id: u64,
    pub generation: u64,
    pub parent: u64,
    pub uuid: Option<String>,
    pub parent_uuid: Option<String>,
    pub path: String,
}

/// Parse `btrfs subvolume list [-p -u -q]` output (keyword/value pairs,
/// the path being the rest of the line).
pub fn parse_list(txt: &str) -> Vec<ListedSubvol> {
    txt.lines()
        .filter(|l| l.starts_with("ID "))
        .map(|l| {
            let (head, path) = l.split_once(" path ").expect("path column");
            let w: Vec<&str> = head.split_whitespace().collect();
            let get = |k: &str| {
                w.windows(2)
                    .find(|p| p[0] == k)
                    .map(|p| p[1].to_string())
                    .filter(|v| v != "-")
            };
            ListedSubvol {
                id: get("ID").unwrap().parse().unwrap(),
                generation: get("gen").unwrap().parse().unwrap(),
                parent: get("parent").map(|v| v.parse().unwrap()).unwrap_or(5),
                uuid: get("uuid"),
                parent_uuid: get("parent_uuid"),
                path: path.to_string(),
            }
        })
        .collect()
}

/// Check FSBridge's subvolume list against `btrfs subvolume list`.
pub fn check_list(fs: &BtrfsFs, all: &str, ro: &str) -> usize {
    let listed = parse_list(all);
    let ro: Vec<u64> = parse_list(ro).iter().map(|s| s.id).collect();
    let got: BTreeMap<u64, SubvolumeInfo> = fs
        .subvolume_list()
        .unwrap()
        .into_iter()
        .map(|s| (s.id, s))
        .collect();
    let top = &got[&5];
    assert_eq!(top.path.as_deref(), Some(&b""[..]));
    assert_eq!(got.len(), listed.len() + 1, "{got:#?} vs {listed:#?}");
    for l in &listed {
        let g = got
            .get(&l.id)
            .unwrap_or_else(|| panic!("subvolume {} missing", l.id));
        assert_eq!(
            g.path
                .as_deref()
                .map(|p| String::from_utf8_lossy(p).into_owned()),
            Some(l.path.clone()),
            "path of {}",
            l.id
        );
        assert_eq!(g.parent_id, Some(l.parent), "parent of {}", l.id);
        assert_eq!(g.generation, l.generation, "generation of {}", l.id);
        assert_eq!(g.uuid, l.uuid, "uuid of {}", l.id);
        assert_eq!(g.parent_uuid, l.parent_uuid, "parent uuid of {}", l.id);
        assert_eq!(
            g.read_only,
            ro.contains(&l.id),
            "read-only flag of {}",
            l.id
        );
    }
    listed.len()
}

pub fn strict() -> CompareOptions {
    CompareOptions {
        mode: true,
        owner: true,
        mtime_granularity_ns: 1,
        xattrs: true,
        hard_links: true,
        dir_mtime: true,
        ignore: vec![],
    }
}
