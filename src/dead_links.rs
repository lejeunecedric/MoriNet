//! Phase 22 (OPS-02) — the static dead-link scanner (D-07).
//!
//! STATIC + read-only: ZERO network I/O lives in this module (grep-locked —
//! no HTTP client and no git library appear anywhere in the file).
//! `VaultIndex::resolve` is pure in-memory path
//! matching; targets are never fetched. The walker uses `DirEntry::file_type`
//! (lstat semantics) so symlinks and non-regular files are skipped, never
//! followed (T-22-18), and skips dot-dirs plus `_archive`/`node_modules`
//! (convert.rs EXCLUDED_DIRS parity).
//!
//! The report shape is EXACTLY D-10's `{scanned_at, total, links:[{target,
//! page, kind}]}`; `links` is capped at [`MAX_DEAD_LINKS`] while `total` keeps
//! the TRUE count, and every field is clipped to [`MAX_FIELD_CHARS`] chars
//! (T-22-19 — bounded storage).
//!
//! Classification is resolve-FIRST (D-07): a target that resolves to a
//! Page/Asset is clean and never flagged — even `[[Some Page]]` with spaces.
//! Only unresolvable targets are asked to [`is_malformed`], splitting them
//! into `"malformed"` (empty / `...` / whitespace / `<>"\` / `..` segment /
//! trailing slash) vs `"missing"`.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::obsidian::{
    frontmatter,
    links::{Resolved, VaultIndex},
};

/// Cap on recorded links so a hostile vault cannot grow `dead_links_json`
/// without bound (mirrors [`crate::okf::MAX_MISSES`] — T-22-19).
pub const MAX_DEAD_LINKS: usize = 200;

/// Char cap on each recorded field (target/page), mirroring
/// [`crate::okf::MAX_MISS_PATH_CHARS`].
const MAX_FIELD_CHARS: usize = 200;

/// One dead link found by [`scan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeadLink {
    /// The raw wikilink target (alias/section stripped), clipped.
    pub target: String,
    /// The vault-relative path of the page containing the link, clipped.
    pub page: String,
    /// `"missing"` or `"malformed"`.
    pub kind: String,
}

/// The stored dead-links report (exact D-10 shape).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeadLinkReport {
    /// Epoch seconds at scan time.
    pub scanned_at: u64,
    /// The TRUE number of dead links (including any beyond the cap).
    pub total: usize,
    /// Up to [`MAX_DEAD_LINKS`] entries.
    pub links: Vec<DeadLink>,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock after epoch")
        .as_secs()
}

/// Char-safe truncation to [`MAX_FIELD_CHARS`] (`chars().take`, never byte
/// slicing — a slice could split a codepoint). Mirrors `clip_miss_path`.
fn clip_field(s: &str) -> String {
    s.chars().take(MAX_FIELD_CHARS).collect()
}

/// Dirs the walker never enters (convert.rs `EXCLUDED_DIRS` parity) plus the
/// dot-prefix rule from `is_excluded_dir`.
const EXCLUDED_DIRS: &[&str] = &["_archive", "node_modules"];

fn is_excluded_dir(name: &str) -> bool {
    name.starts_with('.') || EXCLUDED_DIRS.contains(&name)
}

/// Walk `dir` collecting forward-slash relative paths of REGULAR files only.
///
/// `DirEntry::file_type()` is lstat semantics: a symlink reports as a
/// symlink, never as its target — so symlinked files and dirs are skipped,
/// never followed (T-22-18, the zip-9 lesson), and non-regular files (fifos,
/// sockets, devices) are skipped too. Dotfiles/dot-dirs and
/// `_archive`/`node_modules` are skipped (convert.rs parity). ALL file types
/// are included (not just `.md`) so asset/embed targets resolve exactly as
/// they do at build time. Sorted for deterministic resolution order.
fn collect_files(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue; // unreadable dir: skip, never error the scan
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(ftype) = entry.file_type() else {
                continue;
            };
            if ftype.is_dir() {
                if !is_excluded_dir(&name) {
                    stack.push(entry.path());
                }
            } else if ftype.is_file() && !name.starts_with('.') {
                if let Ok(rel) = entry.path().strip_prefix(dir) {
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
            // Symlinks and non-regular files fall through both branches:
            // skipped by design (T-22-18).
        }
    }
    out.sort();
    out
}

/// True when a target that already FAILED to resolve is malformed rather
/// than merely missing (D-07). Resolve-first: this is only ever asked about
/// unresolvable targets, so the whitespace rule never fires on a legitimate
/// `[[Some Page]]` that resolves — spaced links that resolve stay honest.
///
/// Malformed: empty (after trim), contains `...`, contains whitespace,
/// contains `<` / `>` / `"` / `\`, contains a `..` path segment, or ends
/// with `/`.
fn is_malformed(target: &str) -> bool {
    let t = target.trim();
    if t.is_empty() {
        return true;
    }
    if t.contains("...") {
        return true;
    }
    if t.chars().any(char::is_whitespace) {
        return true;
    }
    if t.contains(['<', '>', '"', '\\']) {
        return true;
    }
    if t.split('/').any(|seg| seg == "..") {
        return true;
    }
    t.ends_with('/')
}

/// Scan the vault source tree at `dir` for dead `[[wikilinks]]` (OPS-02).
///
/// STATIC + read-only (D-07): zero network I/O — resolution is pure
/// in-memory path matching via [`VaultIndex::resolve`]. For every `.md`
/// page: strip frontmatter (convert.rs parity — frontmatter literals are not
/// links), collect wikilinks outside fences/code/comments, split alias then
/// section, trim, and resolve. `Resolved::Page`/`Asset` → clean, never
/// flagged; `Resolved::Missing` → classify `malformed` vs `missing`.
///
/// The report is bounded (T-22-19): `total` is the TRUE count of dead links,
/// `links` is capped at [`MAX_DEAD_LINKS`], and every target/page field is
/// char-safely clipped to [`MAX_FIELD_CHARS`]. Unreadable / non-UTF-8 files
/// are skipped, never fatal.
pub fn scan(dir: &Path) -> anyhow::Result<DeadLinkReport> {
    let files = collect_files(dir);
    let index = VaultIndex::build(files.clone());
    let mut links: Vec<DeadLink> = Vec::new();
    let mut total = 0usize;
    for rel in files.iter().filter(|f| f.ends_with(".md")) {
        let Ok(md) = std::fs::read_to_string(dir.join(rel)) else {
            continue; // unreadable / non-UTF-8: skip the file, never error
        };
        let (_, body) = frontmatter::split(&md);
        for inner in crate::obsidian::links::extract_wikilinks(body) {
            // Split alias, then section, then trim (mirrors render_link).
            let inner = inner.as_str();
            let target = inner.split_once('|').map_or(inner, |(t, _)| t);
            let target = target.split_once('#').map_or(target, |(t, _)| t);
            let target = target.trim();
            match index.resolve(target, rel) {
                Resolved::Page(_) | Resolved::Asset(_) => {}
                Resolved::Missing => {
                    total += 1; // TRUE count, including beyond the cap
                    if links.len() < MAX_DEAD_LINKS {
                        links.push(DeadLink {
                            target: clip_field(target),
                            page: clip_field(rel),
                            kind: if is_malformed(target) {
                                "malformed"
                            } else {
                                "missing"
                            }
                            .to_string(),
                        });
                    }
                }
            }
        }
    }
    Ok(DeadLinkReport {
        scanned_at: unix_now(),
        total,
        links,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("morinet-deadlinks-{tag}"));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn page(dir: &Path, rel: &str, content: &str) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, content).unwrap();
    }

    #[test]
    fn scan_classifies_missing_vs_malformed() {
        let dir = fixture("classify");
        page(
            &dir,
            "index.md",
            "See [[nope]] and [[comparisons/...|alias]] and [[entities/king-crimson]].\n",
        );
        page(&dir, "entities/king-crimson.md", "# KC\n");
        let report = scan(&dir).unwrap();
        // The resolved link is NEVER flagged; the two dead ones are.
        assert_eq!(
            report.total, 2,
            "resolved links are not flagged: {report:?}"
        );
        let rows: Vec<(&str, &str, &str)> = report
            .links
            .iter()
            .map(|l| (l.target.as_str(), l.page.as_str(), l.kind.as_str()))
            .collect();
        assert!(rows.contains(&("nope", "index.md", "missing")), "{rows:?}");
        // The B3Wiki anchor case as a synthetic fixture: ellipsis → malformed.
        assert!(
            rows.contains(&("comparisons/...", "index.md", "malformed")),
            "{rows:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_resolves_assets() {
        let dir = fixture("assets");
        page(&dir, "index.md", "![[img.png]] and ![[gone.png]]\n");
        std::fs::write(dir.join("img.png"), b"\x89PNG fake").unwrap();
        let report = scan(&dir).unwrap();
        assert_eq!(
            report.total, 1,
            "only the missing embed is flagged: {report:?}"
        );
        assert_eq!(report.links[0].target, "gone.png");
        assert_eq!(report.links[0].kind, "missing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_caps_at_max_with_true_total() {
        let dir = fixture("caps");
        let mut body = String::new();
        for i in 0..250 {
            body.push_str(&format!("[[dead-{i}]]\n"));
        }
        page(&dir, "index.md", &body);
        let report = scan(&dir).unwrap();
        assert_eq!(report.total, 250, "total is the TRUE count beyond the cap");
        assert_eq!(report.links.len(), MAX_DEAD_LINKS);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_clips_long_fields() {
        let dir = fixture("clips");
        // A >200-char target is clipped to MAX_FIELD_CHARS, char-safely.
        let mb = "é".repeat(260);
        page(&dir, "mb.md", &format!("[[{mb}]]\n"));
        // A page path >200 chars is clipped too.
        page(&dir, &format!("{}.md", "p".repeat(250)), "[[dangling]]\n");
        let report = scan(&dir).unwrap();
        let mb_link = report
            .links
            .iter()
            .find(|l| l.page == "mb.md")
            .expect("mb link recorded");
        assert_eq!(mb_link.target.chars().count(), MAX_FIELD_CHARS);
        assert!(
            mb_link.target.chars().all(|c| c == 'é'),
            "char-safe clip, no split codepoint"
        );
        let deep = report
            .links
            .iter()
            .find(|l| l.target == "dangling")
            .expect("deep-path link recorded");
        assert_eq!(deep.page.chars().count(), MAX_FIELD_CHARS);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_skips_frontmatter_and_symlinks() {
        let dir = fixture("fm-symlink");
        page(
            &dir,
            "index.md",
            "---\ntitle: [[frontmatter-link]]\n---\n\nBody [[body-link]].\n",
        );
        // Files OUTSIDE the vault, reachable only through symlinks (T-22-18).
        let outside = fixture("symlink-outside");
        page(&outside, "secret.md", "[[escaped-target]]\n");
        std::os::unix::fs::symlink(outside.join("secret.md"), dir.join("linked.md")).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("dirlink")).unwrap();
        let report = scan(&dir).unwrap();
        let targets: Vec<&str> = report.links.iter().map(|l| l.target.as_str()).collect();
        assert!(
            targets.contains(&"body-link"),
            "body link scanned: {targets:?}"
        );
        assert!(
            !targets.contains(&"frontmatter-link"),
            "frontmatter is not scanned"
        );
        assert!(
            !targets.contains(&"escaped-target"),
            "symlinked file/dir is not walked"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn scan_skips_excluded_dirs() {
        let dir = fixture("excluded");
        page(&dir, "index.md", "Clean.\n");
        page(&dir, "_archive/old.md", "[[archived-dead]]\n");
        page(&dir, "node_modules/pkg.md", "[[pkg-dead]]\n");
        page(&dir, ".hidden/h.md", "[[hidden-dead]]\n");
        page(&dir, ".dotfile.md", "[[dotfile-dead]]\n");
        let report = scan(&dir).unwrap();
        assert_eq!(
            report.total, 0,
            "excluded dirs/files are never scanned: {:?}",
            report.links
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_empty_dir_is_clean() {
        let dir = fixture("empty");
        let before = unix_now();
        let report = scan(&dir).unwrap();
        let after = unix_now();
        assert_eq!(report.total, 0);
        assert!(report.links.is_empty());
        assert!(
            report.scanned_at >= before && report.scanned_at <= after,
            "scanned_at stamped: {}",
            report.scanned_at
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_malformed_rules() {
        // Malformed: empty, ellipsis, whitespace, invalid chars, `..` segment,
        // trailing slash.
        assert!(is_malformed(""));
        assert!(is_malformed("   "));
        assert!(is_malformed("comparisons/..."));
        assert!(is_malformed("two words"));
        assert!(is_malformed("a<b"));
        assert!(is_malformed("a\"b"));
        assert!(is_malformed("back\\slash"));
        assert!(is_malformed("../escape"));
        assert!(is_malformed("dir/"));
        // NOTE: a spaced target like "Some Page" IS malformed by the rule —
        // but resolve-first means [[Some Page]] that RESOLVES is never asked
        // here, so legitimate spaced links are never flagged (D-07).
        assert!(is_malformed("Some Page"));
        // Clean targets.
        assert!(!is_malformed("entities/king-crimson"));
        assert!(!is_malformed("img.png"));
        assert!(!is_malformed("page-with-dash"));
    }

    #[test]
    fn report_json_roundtrips() {
        let report = DeadLinkReport {
            scanned_at: 1762400000,
            total: 1,
            links: vec![DeadLink {
                target: "nope".to_string(),
                page: "index.md".to_string(),
                kind: "missing".to_string(),
            }],
        };
        let json = serde_json::to_string(&report).unwrap();
        // Exact D-10 shape: {scanned_at, total, links:[{target, page, kind}]}.
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let obj = v.as_object().unwrap();
        assert_eq!(obj.len(), 3, "exact top-level keys: {json}");
        for k in ["scanned_at", "total", "links"] {
            assert!(obj.contains_key(k), "missing key {k}: {json}");
        }
        let link = v["links"][0].as_object().unwrap();
        assert_eq!(link.len(), 3, "exact link keys: {json}");
        for k in ["target", "page", "kind"] {
            assert!(link.contains_key(k), "missing link key {k}: {json}");
        }
        let back: DeadLinkReport = serde_json::from_str(&json).unwrap();
        assert_eq!(back, report);
    }
}
