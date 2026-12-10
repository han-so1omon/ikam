//! `ikam mcp --spec FILE` (E555): the agent server's settings as a build
//! spec (`ikam_kernel::spec`, E510 to E515) instead of flags, so a
//! project's choice of indexes and write plans is a file kept with the
//! project, versioned and shared like any other.
//!
//! ```yaml
//! # Business-case projects: ranked files that also read their names.
//! apiVersion: ikam/v1
//! kind: Build
//! metadata:
//!   name: cases
//! spec:
//!   mcp:
//!     index:
//!       passages: true
//!     rank:
//!       files: true
//!       paths: true
//! ```
//!
//! Every key is off by default ([`MCP_KEYS`]): an empty spec serves what
//! `ikam mcp` served before. An unknown key is refused. A flag given on the
//! command line as well turns its setting on whatever the spec says. The
//! spec is checked and locked in memory (nothing is written to the store);
//! its lock id is logged, so a run names the settings it ran with.

use std::collections::BTreeMap;

use ikam_kernel::spec::{self, Key, Local, Spec, SpecKind, Ty, Value};
use ikam_kernel::{Id, MemStore, Repo};

/// The keys an agent server spec may set, each with today's behaviour as
/// its default.
pub const MCP_KEYS: &[Key] = &[
    Key {
        name: "mcp.index.passages",
        ty: Ty::Bool,
        default: "false",
        doc: "answer `passages` from an index kept as files change (`--passage-index`)",
        since: "E378",
    },
    Key {
        name: "mcp.rank.files",
        ty: Ty::Bool,
        default: "false",
        doc: "build the file ranker at start rather than on the first `rank` (`--rank-files`)",
        since: "E388",
    },
    Key {
        name: "mcp.rank.paths",
        ty: Ty::Bool,
        default: "false",
        doc: "the file ranker also reads each file's path as words (`--rank-paths`)",
        since: "E553",
    },
    Key {
        name: "mcp.write.frames",
        ty: Ty::Word(&["off", "sketch", "seeds"]),
        default: "off",
        doc: "store each written file as a frame against a related stored file when that is smaller (`--write-frames[=seeds]`)",
        since: "E461",
    },
    Key {
        name: "mcp.render.tools",
        ty: Ty::Bool,
        default: "false",
        doc: "serve the render tools, which draw Render chains into the project (`--render-tools`)",
        since: "E569",
    },
    Key {
        name: "mcp.render.hand_edits",
        ty: Ty::Word(&["replace", "keep", "absorb"]),
        default: "replace",
        doc: "what a render tool's draw does with an artifact's file changed since its last draw: replace it, keep it (refuse the call) or take the change into the chain (`--render-hand-edits MODE`)",
        since: "E583",
    },
    Key {
        name: "mcp.spec.patches",
        ty: Ty::Bool,
        default: "false",
        doc: "serve spec_patch: edits to specs as JSON Patches, checked against the keys of the spec's kind and drawn before they are written (`--spec-patches`)",
        since: "E911",
    },
];

/// What a spec sets.
#[derive(Debug, Default, PartialEq)]
pub struct McpSpec {
    pub passages: bool,
    pub rank_files: bool,
    pub rank_paths: bool,
    /// `None` off; `Some(true)` frames with the sketch index, `Some(false)`
    /// with the seed index (as `mcp::take_write_frames`).
    pub frames: Option<bool>,
    /// E569: serve the render tools.
    pub render_tools: bool,
    /// E583: what a draw does with hand edits.
    pub hand_edits: crate::render::HandEdits,
    /// E911: serve the spec_patch tool.
    pub spec_patches: bool,
    /// The lock's id, hex.
    pub id: String,
}

/// Read, check and lock the spec in `text` (from the file at `path`).
pub fn parse(path: &str, text: &str) -> Result<McpSpec, String> {
    let e = |m: String| format!("{path}: {m}");
    let parsed = Spec::parse(text).map_err(|x| e(x.to_string()))?;
    if parsed.kind != SpecKind::Build {
        return Err(e(format!(
            "an mcp spec is kind: Build, not {}",
            parsed.kind.name()
        )));
    }
    let unknown: Vec<&str> = parsed
        .entries
        .keys()
        .filter(|k| !MCP_KEYS.iter().any(|m| m.name == k.as_str()))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(e(format!("unknown keys: {}", unknown.join(", "))));
    }
    let dir = std::path::Path::new(path)
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    let mut scratch = Repo::new(MemStore::default());
    let lock = spec::lock(
        &mut scratch,
        text,
        spec::Origin::Disk(dir),
        MCP_KEYS,
        &mut Local,
    )
    .map_err(|x| e(x.to_string()))?;
    settings(&lock.text, &lock.id).map_err(e)
}

/// The agent server's settings from its lock's text and id, read from a
/// file or from the store's config graph (`--config NAME`, E711).
pub fn settings(lock: &str, id: &Id) -> Result<McpSpec, String> {
    let e = |m: String| m;
    let entries: BTreeMap<String, Value> = Spec::parse(lock).map_err(|x| e(x.to_string()))?.entries;
    let on = |k: &str| matches!(entries.get(k), Some(Value::Bool(true)));
    let frames = match entries.get("mcp.write.frames") {
        Some(Value::Word(w)) if w == "sketch" => Some(true),
        Some(Value::Word(w)) if w == "seeds" => Some(false),
        _ => None,
    };
    Ok(McpSpec {
        passages: on("mcp.index.passages"),
        rank_files: on("mcp.rank.files"),
        rank_paths: on("mcp.rank.paths"),
        frames,
        render_tools: on("mcp.render.tools"),
        spec_patches: on("mcp.spec.patches"),
        hand_edits: match entries.get("mcp.render.hand_edits") {
            Some(Value::Word(w)) => crate::render::HandEdits::parse(w).map_err(e)?,
            _ => crate::render::HandEdits::Replace,
        },
        id: id.to_hex(),
    })
}

/// Take `--spec FILE` (or `--config NAME`, an object of the store's own
/// config graph, E711; `mcp/default` with neither) out of `args` and read
/// it. The shipped default reads as no spec, as before.
pub fn take(args: &mut Vec<String>, store_dir: &str) -> Result<Option<McpSpec>, String> {
    let has_spec = args.iter().any(|a| a == "--spec");
    let name = crate::configcmd::take(args, has_spec)?;
    let Some(i) = args.iter().position(|a| a == "--spec") else {
        return match crate::configcmd::read(store_dir, "mcp", name.as_deref())? {
            Some(r) => settings(&r.text, &r.id).map(Some),
            None => Ok(None),
        };
    };
    if i + 1 >= args.len() {
        return Err("--spec FILE (an mcp build spec in YAML)".into());
    }
    let path = args.remove(i + 1);
    args.remove(i);
    let text = std::fs::read_to_string(&path).map_err(|x| format!("{path}: {x}"))?;
    parse(&path, &text).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(body: &str) -> String {
        let mut out = String::from("apiVersion: ikam/v1\nkind: Build\nspec:\n");
        for l in body.lines() {
            out.push_str("  ");
            out.push_str(l);
            out.push('\n');
        }
        out
    }

    #[test]
    fn an_empty_spec_is_every_default_and_keys_nest_or_dot() {
        let empty = parse("s.yaml", &spec("{}")).unwrap();
        assert_eq!(
            (
                empty.passages,
                empty.rank_files,
                empty.rank_paths,
                empty.frames
            ),
            (false, false, false, None)
        );
        let nested = parse(
            "s.yaml",
            &spec("mcp:\n  rank:\n    paths: true\n    files: true"),
        )
        .unwrap();
        let dotted = parse(
            "s.yaml",
            &spec("mcp.rank.paths: true\nmcp.rank.files: true"),
        )
        .unwrap();
        assert!(nested.rank_paths && nested.rank_files && !nested.passages);
        assert_eq!(nested, dotted);
        assert_ne!(nested.id, empty.id);
        let seeds = parse("s.yaml", &spec("mcp.write.frames: seeds")).unwrap();
        assert_eq!(seeds.frames, Some(false));
        let sketch = parse("s.yaml", &spec("mcp.write.frames: sketch")).unwrap();
        assert_eq!(sketch.frames, Some(true));
        assert!(!empty.render_tools);
        let render = parse("s.yaml", &spec("mcp:\n  render:\n    tools: true")).unwrap();
        assert!(render.render_tools && !render.passages);
        assert_eq!(render.hand_edits, crate::render::HandEdits::Replace);
        let absorb = parse("s.yaml", &spec("mcp.render.hand_edits: absorb")).unwrap();
        assert_eq!(absorb.hand_edits, crate::render::HandEdits::Absorb);
        assert!(parse("s.yaml", &spec("mcp.render.hand_edits: always")).is_err());
        assert!(!empty.spec_patches && !render.spec_patches);
        let patches = parse("s.yaml", &spec("mcp.spec.patches: true")).unwrap();
        assert!(patches.spec_patches && !patches.render_tools);
        assert!(parse("s.yaml", &spec("mcp.spec.patches: yes please")).is_err());
    }

    #[test]
    fn unknown_keys_wrong_types_and_other_kinds_are_refused() {
        assert!(
            parse("s.yaml", &spec("mcp.rank.path: true"))
                .unwrap_err()
                .contains("unknown keys")
        );
        assert!(parse("s.yaml", &spec("mcp.rank.paths: 3")).is_err());
        assert!(parse("s.yaml", &spec("mcp.write.frames: always")).is_err());
        let load = "apiVersion: ikam/v1\nkind: Template\nspec:\n  mcp.rank.paths: true\n";
        assert!(parse("s.yaml", load).is_err());
    }
}
