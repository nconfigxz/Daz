//! File operations rooted at a session project directory.
//!
//! Safety: every path is resolved through [`SessionRoot::resolve`], which
//! rejects absolute paths, `..` components and symlink escapes, so no tool
//! call can touch anything outside the session project. Outputs are shaped
//! for the model with explicit truncation hints.

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use daz_core::error::{CoreError, CoreResult};
use serde_json::Value;

const MAX_READ_CHARS: usize = 60_000;
const MAX_CHAR_WINDOW: usize = 20_000;
const MAX_GREP_RESULTS: usize = 80;
const MAX_GREP_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_TREE_ENTRIES: usize = 300;
const MAX_GLOB_RESULTS: usize = 200;
const SKIP_DIRS: [&str; 4] = [".daz", ".git", "node_modules", "dist"];

/// The per-session project directory root. All daz file tools operate inside.
pub struct SessionRoot {
    root: PathBuf,
}

impl SessionRoot {
    pub fn new(base: &Path) -> CoreResult<Self> {
        fs::create_dir_all(base)?;
        let root = base.canonicalize().unwrap_or_else(|_| base.to_path_buf());
        Ok(SessionRoot { root })
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    fn internal_dir(&self) -> PathBuf {
        self.root.join(".daz")
    }

    /// Spill directory for oversized tool outputs (pointers for the model).
    pub fn outputs_dir(&self) -> PathBuf {
        self.internal_dir().join("outputs")
    }

    pub fn snapshots_dir(&self) -> PathBuf {
        self.internal_dir().join("snapshots")
    }

    /// Resolve a project-relative path, refusing anything that escapes the
    /// root (absolute paths, `..`, symlink hops).
    pub fn resolve(&self, rel: &str) -> CoreResult<PathBuf> {
        let rel = rel.trim();
        if rel.is_empty() {
            return Ok(self.root.clone());
        }
        let p = Path::new(rel);
        if p.is_absolute() {
            return Err(CoreError::InvalidInput(
                "path must be relative to the project root".into(),
            ));
        }
        for comp in p.components() {
            match comp {
                Component::Normal(_) | Component::CurDir => {}
                other => {
                    return Err(CoreError::InvalidInput(format!(
                        "illegal path component: {other:?}"
                    )))
                }
            }
        }
        let joined = self.root.join(p);
        let mut anc = joined.clone();
        while !anc.exists() {
            match anc.parent() {
                Some(parent) => anc = parent.to_path_buf(),
                None => return Err(CoreError::NotFound(rel.to_string())),
            }
        }
        let canon = anc.canonicalize()?;
        if !canon.starts_with(&self.root) {
            return Err(CoreError::InvalidInput("path escapes project root".into()));
        }
        Ok(joined)
    }

    /// Read a file. Line window (`offset_line`/`limit_lines`, 1-based,
    /// inclusive) or character window (`char_offset`/`char_len`) for huge
    /// single-line (minified) files. Output is capped with an explicit hint.
    pub fn read(
        &self,
        rel: &str,
        offset_line: Option<usize>,
        limit_lines: Option<usize>,
        char_offset: Option<usize>,
        char_len: Option<usize>,
    ) -> CoreResult<String> {
        let path = self.resolve(rel)?;
        let meta = fs::metadata(&path)?;
        if meta.is_dir() {
            return Err(CoreError::InvalidInput(format!("{rel} is a directory")));
        }
        let bytes = fs::read(&path)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let total_chars = text.chars().count();

        if let Some(off) = char_offset {
            let start = off.min(total_chars);
            let len = char_len.unwrap_or(MAX_CHAR_WINDOW).min(MAX_CHAR_WINDOW);
            let end = (start + len).min(total_chars);
            let slice: String = text.chars().skip(start).take(end - start).collect();
            let mut out = String::new();
            if start > 0 {
                out.push_str(&format!("[char window {start}..{end} of {total_chars}]\n"));
            }
            out.push_str(&slice);
            if end < total_chars {
                out.push_str(&format!(
                    "\n[{total_chars} - {end} chars remain: raise char_offset to continue]"
                ));
            }
            return Ok(out);
        }

        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let start = offset_line
            .map(|o| o.saturating_sub(1))
            .unwrap_or(0)
            .min(total);
        let end = limit_lines.map(|l| (start + l).min(total)).unwrap_or(total);
        let mut out = String::new();
        if start > 0 || end < total {
            out.push_str(&format!("[lines {}..{} of {total}]\n", start + 1, end));
        }
        out.push_str(&lines[start..end].join("\n"));
        let out = shape(out, MAX_READ_CHARS, "raise offset_line/limit_lines");
        Ok(out)
    }

    /// Atomic write: parent dirs created, temp file + rename.
    pub fn write(&self, rel: &str, content: &str) -> CoreResult<u64> {
        let path = self.resolve(rel)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!(
            "daztmp{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(content.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        Ok(content.len() as u64)
    }

    /// Replace lines `[start_line, end_line]` (1-based, inclusive) with
    /// `new_text`. Returns the number of replaced lines.
    pub fn edit_lines(
        &self,
        rel: &str,
        start_line: usize,
        end_line: usize,
        new_text: &str,
    ) -> CoreResult<usize> {
        if start_line == 0 || end_line < start_line {
            return Err(CoreError::InvalidInput(
                "need 1-based start_line <= end_line".into(),
            ));
        }
        let path = self.resolve(rel)?;
        let bytes = fs::read(&path)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let mut lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
        if start_line > lines.len() {
            return Err(CoreError::InvalidInput(format!(
                "start_line {start_line} beyond end of file ({} lines)",
                lines.len()
            )));
        }
        let end = end_line.min(lines.len());
        let count = end - start_line + 1;
        let replacement_lines: Vec<String> = if new_text.is_empty() {
            Vec::new()
        } else {
            new_text
                .trim_end_matches('\n')
                .split('\n')
                .map(|s| s.to_string())
                .collect()
        };
        let keep_tail = lines.split_off(end);
        lines.truncate(start_line - 1);
        lines.extend(replacement_lines);
        lines.extend(keep_tail);
        self.write(rel, &lines.join("\n"))?;
        Ok(count)
    }

    /// Search/replace. `all = false` replaces only the first occurrence.
    /// Returns the number of replacements made.
    pub fn replace(
        &self,
        rel: &str,
        search: &str,
        replacement: &str,
        all: bool,
    ) -> CoreResult<usize> {
        if search.is_empty() {
            return Err(CoreError::InvalidInput("search must not be empty".into()));
        }
        let path = self.resolve(rel)?;
        let bytes = fs::read(&path)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let count = text.matches(search).count();
        if count == 0 {
            return Err(CoreError::NotFound(format!(
                "search text not found in {rel}"
            )));
        }
        let new_text = if all {
            text.replace(search, replacement)
        } else {
            text.replacen(search, replacement, 1)
        };
        self.write(rel, &new_text)?;
        Ok(if all { count } else { 1 })
    }

    pub fn create_dir(&self, rel: &str) -> CoreResult<()> {
        let path = self.resolve(rel)?;
        fs::create_dir_all(path)?;
        Ok(())
    }

    /// Delete a file or a directory (recursively). Refuses the root itself
    /// and the internal `.daz` directory.
    pub fn delete(&self, rel: &str) -> CoreResult<()> {
        let path = self.resolve(rel)?;
        if path == self.root {
            return Err(CoreError::InvalidInput(
                "refusing to delete project root".into(),
            ));
        }
        if path == self.internal_dir() {
            return Err(CoreError::InvalidInput("refusing to delete .daz".into()));
        }
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn move_path(&self, from: &str, to: &str) -> CoreResult<()> {
        let src = self.resolve(from)?;
        let dst = self.resolve(to)?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(src, dst)?;
        Ok(())
    }

    pub fn copy_path(&self, from: &str, to: &str) -> CoreResult<()> {
        let src = self.resolve(from)?;
        let dst = self.resolve(to)?;
        copy_any(&src, &dst)?;
        Ok(())
    }

    /// Compact tree of the project, skipping heavy/hidden dirs.
    pub fn tree(&self, max_depth: usize) -> CoreResult<String> {
        let max_depth = max_depth.clamp(1, 12);
        let mut entries: Vec<(PathBuf, bool)> = Vec::new();
        let mut skipped = 0usize;
        let walker = walkdir::WalkDir::new(&self.root)
            .min_depth(1)
            .max_depth(max_depth)
            .sort_by_file_name()
            .into_iter()
            .filter_entry(|e| {
                if e.depth() == 0 {
                    return true;
                }
                let name = e.file_name().to_string_lossy();
                !(e.file_type().is_dir()
                    && (SKIP_DIRS.iter().any(|s| name == *s)
                        || (e.depth() > 1 && name.starts_with('.'))))
            });
        for e in walker {
            let e = e.map_err(|e| CoreError::Other(format!("walk: {e}")))?;
            let name = e.file_name().to_string_lossy().to_string();
            if e.file_type().is_dir() {
                if SKIP_DIRS.contains(&name.as_str()) {
                    skipped += 1;
                    continue;
                }
                if e.depth() > 1 && name.starts_with('.') {
                    skipped += 1;
                    continue;
                }
                entries.push((e.path().to_path_buf(), true));
            } else {
                entries.push((e.path().to_path_buf(), false));
            }
        }
        let mut out = String::new();
        let total = entries.len();
        for (path, is_dir) in entries.iter().take(MAX_TREE_ENTRIES) {
            let rel = path
                .strip_prefix(&self.root)
                .unwrap_or(path)
                .to_string_lossy()
                .to_string();
            let depth = rel.matches('/').count() as u32 + 1;
            out.push_str(&format!("{}{}/\n", "  ".repeat((depth - 1) as usize), rel));
            let _ = is_dir;
        }
        if total > MAX_TREE_ENTRIES {
            out.push_str(&format!(
                "[{total} entries total, showing first {MAX_TREE_ENTRIES} — narrow with grep/glob or raise depth]"
            ));
        }
        if skipped > 0 {
            out.push_str(&format!("[skipped {skipped} ignored/hidden dirs]"));
        }
        Ok(out)
    }

    /// Grep with regex. Returns `rel:line: text` lines, capped, with a hint
    /// telling the model how to narrow the search.
    pub fn grep(&self, pattern: &str, glob_filter: Option<&str>) -> CoreResult<String> {
        let re = regex::Regex::new(pattern)
            .map_err(|e| CoreError::InvalidInput(format!("bad regex: {e}")))?;
        let filter = match glob_filter {
            Some(g) => Some(
                globset::GlobBuilder::new(g)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| CoreError::InvalidInput(format!("bad glob: {e}")))?
                    .compile_matcher(),
            ),
            None => None,
        };
        let mut out = String::new();
        let mut shown = 0usize;
        let mut total = 0usize;
        let walker = walkdir::WalkDir::new(&self.root)
            .min_depth(1)
            .sort_by_file_name();
        for e in walker {
            let e = e.map_err(|e| CoreError::Other(format!("walk: {e}")))?;
            if !e.file_type().is_file() {
                continue;
            }
            let name = e.file_name().to_string_lossy().to_string();
            if e.depth() > 1 && name.starts_with('.') {
                continue;
            }
            if let Ok(meta) = e.metadata() {
                if meta.len() > MAX_GREP_FILE_BYTES {
                    continue;
                }
            }
            let rel = e
                .path()
                .strip_prefix(&self.root)
                .unwrap_or(e.path())
                .to_string_lossy()
                .to_string();
            if rel.starts_with(".daz/") {
                continue;
            }
            if let Some(f) = &filter {
                if !f.is_match(&rel) {
                    continue;
                }
            }
            let bytes = match fs::read(e.path()) {
                Ok(b) => b,
                Err(_) => continue,
            };
            let text = String::from_utf8_lossy(&bytes);
            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    total += 1;
                    if shown < MAX_GREP_RESULTS {
                        let trimmed = line.trim();
                        let trimmed = if trimmed.len() > 200 {
                            &trimmed[..200]
                        } else {
                            trimmed
                        };
                        out.push_str(&format!("{rel}:{}: {}\n", i + 1, trimmed));
                        shown += 1;
                    }
                }
            }
        }
        if total > shown {
            out.push_str(&format!(
                "[{total} matches total, showing first {shown} — narrow the pattern or use a glob filter]"
            ));
        }
        if total == 0 {
            out.push_str("[no matches]");
        }
        Ok(out)
    }

    pub fn glob(&self, pattern: &str) -> CoreResult<String> {
        let gm = globset::GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .map_err(|e| CoreError::InvalidInput(format!("bad glob: {e}")))?
            .compile_matcher();
        let mut out = String::new();
        let mut shown = 0usize;
        let mut total = 0usize;
        let walker = walkdir::WalkDir::new(&self.root)
            .min_depth(1)
            .sort_by_file_name();
        for e in walker {
            let Ok(e) = e else { continue };
            if !e.file_type().is_file() {
                continue;
            }
            let rel = e
                .path()
                .strip_prefix(&self.root)
                .unwrap_or(e.path())
                .to_string_lossy()
                .to_string();
            if rel.starts_with(".daz/") {
                continue;
            }
            if gm.is_match(&rel) {
                total += 1;
                if shown < MAX_GLOB_RESULTS {
                    out.push_str(&rel);
                    out.push('\n');
                    shown += 1;
                }
            }
        }
        if total > shown {
            out.push_str(&format!("[{total} files total, showing first {shown}]"));
        }
        if total == 0 {
            out.push_str("[no matches]");
        }
        Ok(out)
    }

    /// Unified diff between two project files (either may be absent).
    pub fn diff(&self, path_a: &str, path_b: &str) -> CoreResult<String> {
        let read_or_empty = |rel: &str| -> CoreResult<String> {
            let p = self.resolve(rel)?;
            if !p.exists() {
                return Ok(String::new());
            }
            Ok(String::from_utf8_lossy(&fs::read(&p)?).into_owned())
        };
        let a = read_or_empty(path_a)?;
        let b = read_or_empty(path_b)?;
        let diff = similar::TextDiff::from_lines(&a, &b);
        let mut out = String::new();
        out.push_str(&format!("--- {path_a}\n+++ {path_b}\n"));
        out.push_str(&diff.unified_diff().to_string());
        if out.len() > MAX_READ_CHARS {
            let mut cut = MAX_READ_CHARS;
            while !out.is_char_boundary(cut) {
                cut -= 1;
            }
            out.truncate(cut);
            out.push_str("\n[diff truncated]");
        }
        Ok(out)
    }

    /// Snapshot the whole project (excluding `.daz`) into `.daz/snapshots/`.
    pub fn snapshot(&self, label: &str) -> CoreResult<String> {
        let id = format!(
            "{}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            sanitize_label(label)
        );
        let dst = self.snapshots_dir().join(&id);
        fs::create_dir_all(&dst)?;
        copy_tree(&self.root, &dst, &self.internal_dir())?;
        Ok(id)
    }

    /// Restore the project from a snapshot (project files are cleared first,
    /// `.daz` itself is preserved).
    pub fn restore(&self, snapshot_id: &str) -> CoreResult<()> {
        let src = self.snapshots_dir().join(sanitize_label(snapshot_id));
        if !src.is_dir() {
            return Err(CoreError::NotFound(format!("snapshot {snapshot_id}")));
        }
        let internal = self.internal_dir();
        for e in fs::read_dir(&self.root)? {
            let e = e?;
            let p = e.path();
            if p == internal {
                continue;
            }
            if p.is_dir() {
                fs::remove_dir_all(p)?;
            } else {
                fs::remove_file(p)?;
            }
        }
        copy_tree(&src, &self.root, &src.join(".daz"))?;
        Ok(())
    }

    pub fn project_size(&self) -> CoreResult<u64> {
        let mut total = 0u64;
        let walker = walkdir::WalkDir::new(&self.root).min_depth(1);
        for e in walker {
            let Ok(e) = e else { continue };
            if let Ok(meta) = e.metadata() {
                if meta.is_file() {
                    total += meta.len();
                }
            }
        }
        Ok(total)
    }

    pub fn entry_point(&self) -> Option<String> {
        for candidate in ["index.html", "src/index.html", "game.html", "main.html"] {
            if self
                .resolve(candidate)
                .map(|p| p.is_file())
                .unwrap_or(false)
            {
                return Some(candidate.to_string());
            }
        }
        None
    }

    /// Dispatch a file tool by name with JSON args. This is the single
    /// binding point the FFI layer registers into the agent's tool registry.
    pub fn dispatch(&self, name: &str, args: &Value) -> CoreResult<String> {
        let s = |k: &str| -> CoreResult<String> {
            args.get(k)
                .and_then(|v| v.as_str())
                .map(|v| v.to_string())
                .ok_or_else(|| CoreError::InvalidInput(format!("missing string arg: {k}")))
        };
        let opt_usize = |k: &str| -> CoreResult<Option<usize>> {
            Ok(args.get(k).and_then(|v| v.as_u64()).map(|v| v as usize))
        };
        match name {
            "read_file" => {
                let path = s("path")?;
                self.read(
                    &path,
                    opt_usize("offset_line")?,
                    opt_usize("limit_lines")?,
                    opt_usize("char_offset")?,
                    opt_usize("char_len")?,
                )
            }
            "write_file" => {
                let path = s("path")?;
                let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
                let n = self.write(&path, content)?;
                Ok(format!("wrote {n} bytes to {path}"))
            }
            "edit_lines" => {
                let path = s("path")?;
                let start = opt_usize("start_line")?
                    .ok_or_else(|| CoreError::InvalidInput("missing start_line".into()))?;
                let end = opt_usize("end_line")?
                    .ok_or_else(|| CoreError::InvalidInput("missing end_line".into()))?;
                let new_text = args.get("new_text").and_then(|v| v.as_str()).unwrap_or("");
                let n = self.edit_lines(&path, start, end, new_text)?;
                Ok(format!("replaced {n} line(s) in {path}"))
            }
            "replace" => {
                let path = s("path")?;
                let search = s("search")?;
                let replacement = args
                    .get("replace_with")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let all = args.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
                let n = self.replace(&path, &search, replacement, all)?;
                Ok(format!("{n} replacement(s) in {path}"))
            }
            "create_dir" => {
                let path = s("path")?;
                self.create_dir(&path)?;
                Ok(format!("created dir {path}"))
            }
            "delete_path" => {
                let path = s("path")?;
                self.delete(&path)?;
                Ok(format!("deleted {path}"))
            }
            "move_path" => {
                let from = s("from")?;
                let to = s("to")?;
                self.move_path(&from, &to)?;
                Ok(format!("moved {from} -> {to}"))
            }
            "copy_path" => {
                let from = s("from")?;
                let to = s("to")?;
                self.copy_path(&from, &to)?;
                Ok(format!("copied {from} -> {to}"))
            }
            "list_tree" => {
                let depth = args.get("max_depth").and_then(|v| v.as_u64()).unwrap_or(4) as usize;
                self.tree(depth)
            }
            "grep" => {
                let pattern = s("pattern")?;
                let glob_filter = args.get("glob").and_then(|v| v.as_str());
                self.grep(&pattern, glob_filter)
            }
            "glob" => {
                let pattern = s("pattern")?;
                self.glob(&pattern)
            }
            "diff" => {
                let a = s("path_a")?;
                let b = s("path_b")?;
                self.diff(&a, &b)
            }
            "snapshot" => {
                let label = args
                    .get("label")
                    .and_then(|v| v.as_str())
                    .unwrap_or("manual");
                let id = self.snapshot(label)?;
                Ok(format!("snapshot {id}"))
            }
            "restore" => {
                let id = s("snapshot_id")?;
                self.restore(&id)?;
                Ok(format!("restored snapshot {id}"))
            }
            "project_size" => Ok(format!("{} bytes", self.project_size()?)),
            other => Err(CoreError::InvalidInput(format!(
                "unknown file tool: {other}"
            ))),
        }
    }
}

fn sanitize_label(label: &str) -> String {
    let cleaned: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "manual".to_string()
    } else {
        cleaned
    }
}

fn shape(out: String, max: usize, hint: &str) -> String {
    if out.len() <= max {
        return out;
    }
    let mut cut = max;
    while !out.is_char_boundary(cut) {
        cut -= 1;
    }
    let mut taken = &out[..cut];
    // Cut back to the last complete line for readability.
    if let Some(pos) = taken.rfind('\n') {
        taken = &taken[..=pos];
    }
    format!(
        "{taken}\n[truncated: {} more chars — {hint}]",
        out.len() - cut
    )
}

fn copy_any(src: &Path, dst: &Path) -> CoreResult<()> {
    if src.is_dir() {
        copy_tree(src, dst, &PathBuf::from("/nonexistent-skip-none"))?;
    } else {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dst)?;
    }
    Ok(())
}

/// Recursively copy `from` into `to`, skipping the `skip` directory.
fn copy_tree(from: &Path, to: &Path, skip: &Path) -> CoreResult<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let p = e.path();
        if p == skip {
            continue;
        }
        let dst = to.join(e.file_name());
        if p.is_dir() {
            copy_tree(&p, &dst, skip)?;
        } else {
            fs::copy(&p, &dst)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_root(tag: &str) -> (PathBuf, SessionRoot) {
        let base = std::env::temp_dir().join(format!(
            "daz_fs_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .subsec_nanos()
        ));
        (base.clone(), SessionRoot::new(&base).unwrap())
    }

    #[test]
    fn rejects_path_traversal() {
        let (_b, root) = temp_root("traversal");
        for bad in ["../escape", "/etc/passwd", "a/../../up"] {
            assert!(root.resolve(bad).is_err(), "must reject {bad}");
        }
        // On Linux a backslash is a normal path character; only POSIX
        // semantics apply here.
        assert!(root.resolve("c:\\windows").is_ok());
        assert!(root.resolve("ok/path.txt").is_ok());
    }

    #[test]
    fn write_read_roundtrip_and_no_tmp_leftovers() {
        let (base, root) = temp_root("roundtrip");
        root.write("src/index.html", "<html></html>").unwrap();
        let got = root.read("src/index.html", None, None, None, None).unwrap();
        assert_eq!(got, "<html></html>");
        let leftovers: Vec<_> = fs::read_dir(base.join("src"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("daztmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files must be renamed away");
    }

    #[test]
    fn read_line_windows_are_1_based_inclusive() {
        let (_b, root) = temp_root("lines");
        root.write("f.txt", "one\ntwo\nthree\nfour\nfive").unwrap();
        let out = root.read("f.txt", Some(2), Some(2), None, None).unwrap();
        assert!(out.contains("[lines 2..3 of 5]"));
        assert!(out.contains("two\nthree"));
        assert!(!out.contains("one"));
    }

    #[test]
    fn read_char_window_for_minified_files() {
        let (_b, root) = temp_root("chars");
        let big: String = "x".repeat(50_000);
        root.write("min.js", &big).unwrap();
        let out = root.read("min.js", None, None, Some(0), Some(10)).unwrap();
        assert!(out.contains("chars remain"));
        assert_eq!(out.matches('x').count(), 10);
        // Window touching the end has no "remain" hint.
        let out2 = root
            .read("min.js", None, None, Some(49_995), Some(100))
            .unwrap();
        assert_eq!(out2.matches('x').count(), 5);
        assert!(!out2.contains("chars remain"));
    }

    #[test]
    fn whole_read_is_capped_with_hint() {
        let (_b, root) = temp_root("cap");
        let big: String = "z".repeat(MAX_READ_CHARS + 5_000);
        root.write("big.txt", &big).unwrap();
        let out = root.read("big.txt", None, None, None, None).unwrap();
        assert!(out.contains("truncated"));
        assert!(out.len() < MAX_READ_CHARS + 200);
    }

    #[test]
    fn edit_lines_splices_range() {
        let (_b, root) = temp_root("edit");
        root.write("app.js", "a\nb\nc\nd\ne").unwrap();
        let n = root.edit_lines("app.js", 2, 3, "B1\nB2\nB3").unwrap();
        assert_eq!(n, 2);
        let got = root.read("app.js", None, None, None, None).unwrap();
        assert_eq!(got, "a\nB1\nB2\nB3\nd\ne");
    }

    #[test]
    fn edit_lines_rejects_out_of_range() {
        let (_b, root) = temp_root("editrange");
        root.write("f.txt", "one line").unwrap();
        assert!(root.edit_lines("f.txt", 5, 6, "x").is_err());
        assert!(root.edit_lines("f.txt", 0, 1, "x").is_err());
    }

    #[test]
    fn replace_first_and_all() {
        let (_b, root) = temp_root("replace");
        root.write("f.txt", "cat dog cat dog").unwrap();
        let n = root.replace("f.txt", "cat", "bird", false).unwrap();
        assert_eq!(n, 1);
        assert_eq!(
            root.read("f.txt", None, None, None, None).unwrap(),
            "bird dog cat dog"
        );
        let n = root.replace("f.txt", "dog", "fish", true).unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            root.read("f.txt", None, None, None, None).unwrap(),
            "bird fish cat fish"
        );
        assert!(root.replace("f.txt", "nope", "x", true).is_err());
    }

    #[test]
    fn move_copy_delete() {
        let (_b, root) = temp_root("mcd");
        root.write("a.txt", "data").unwrap();
        root.move_path("a.txt", "dir/b.txt").unwrap();
        assert!(!root.resolve("a.txt").unwrap().exists());
        root.copy_path("dir/b.txt", "c.txt").unwrap();
        assert_eq!(root.read("c.txt", None, None, None, None).unwrap(), "data");
        root.delete("dir").unwrap();
        assert!(!root.resolve("dir").unwrap().exists());
        assert!(root.delete("").is_err(), "must refuse root");
    }

    #[test]
    fn tree_skips_heavy_dirs_and_caps() {
        let (base, root) = temp_root("tree");
        root.write("index.html", "<html></html>").unwrap();
        root.write("src/deep/nested/game.js", "console.log(1)")
            .unwrap();
        fs::create_dir_all(base.join("node_modules/leftpad")).unwrap();
        fs::write(base.join("node_modules/leftpad/index.js"), "x").unwrap();
        let t = root.tree(4).unwrap();
        assert!(t.contains("index.html"));
        assert!(t.contains("src/deep/nested/game.js"));
        assert!(!t.contains("node_modules"));
    }

    #[test]
    fn grep_finds_and_hints_when_capped() {
        let (_b, root) = temp_root("grep");
        let mut big = String::new();
        for i in 0..(MAX_GREP_RESULTS + 20) {
            big.push_str(&format!("line {i}: needle here\n"));
        }
        root.write("data.txt", &big).unwrap();
        root.write("other.txt", "nothing to see").unwrap();
        let out = root.grep("needle", None).unwrap();
        assert!(out.contains("data.txt:1:"));
        assert!(out.contains("matches total"));
        let filtered = root.grep("needle", Some("*.txt")).unwrap();
        assert!(filtered.contains("data.txt"));
        let none = root.grep("zzzznotfound", None).unwrap();
        assert!(none.contains("no matches"));
    }

    #[test]
    fn glob_matches_relative_paths() {
        let (_b, root) = temp_root("glob");
        root.write("a.png", "").unwrap();
        root.write("sub/b.png", "").unwrap();
        root.write("c.jpg", "").unwrap();
        let out = root.glob("**/*.png").unwrap();
        assert!(out.contains("a.png"));
        assert!(out.contains("sub/b.png"));
        assert!(!out.contains("c.jpg"));
    }

    #[test]
    fn diff_shows_unified_hunks() {
        let (_b, root) = temp_root("diff");
        root.write("v1.txt", "a\nb\nc\n").unwrap();
        root.write("v2.txt", "a\nB\nc\n").unwrap();
        let out = root.diff("v1.txt", "v2.txt").unwrap();
        assert!(out.contains("--- v1.txt"));
        assert!(out.contains("+++ v2.txt"));
        assert!(out.contains("-b"));
        assert!(out.contains("+B"));
    }

    #[test]
    fn snapshot_restore_roundtrip() {
        let (base, root) = temp_root("snap");
        root.write("game.js", "v1").unwrap();
        let id = root.snapshot("before-refactor").unwrap();
        assert!(base.join(".daz/snapshots").join(&id).is_dir());
        root.write("game.js", "v2").unwrap();
        root.write("extra.js", "new").unwrap();
        root.restore(&id).unwrap();
        assert_eq!(root.read("game.js", None, None, None, None).unwrap(), "v1");
        assert!(!root.resolve("extra.js").unwrap().exists());
        assert!(root.restore("does-not-exist").is_err());
    }

    #[test]
    fn dispatch_write_read_edit_delete() {
        let (_b, root) = temp_root("dispatch");
        let out = root
            .dispatch(
                "write_file",
                &json!({"path": "index.html", "content": "<h1>hi</h1>"}),
            )
            .unwrap();
        assert!(out.contains("wrote"));
        let out = root
            .dispatch("read_file", &json!({"path": "index.html"}))
            .unwrap();
        assert!(out.contains("<h1>hi</h1>"));
        let out = root
            .dispatch("edit_lines", &json!({"path": "index.html", "start_line": 1, "end_line": 1, "new_text": "<p>x</p>"}))
            .unwrap();
        assert!(out.contains("replaced 1"));
        let out = root
            .dispatch("delete_path", &json!({"path": "index.html"}))
            .unwrap();
        assert!(out.contains("deleted"));
        let out = root
            .dispatch("read_file", &json!({"path": "index.html"}))
            .is_err();
        assert!(out, "reading deleted file must fail");
        assert!(root.dispatch("nope", &json!({})).is_err());
        assert!(
            root.dispatch("write_file", &json!({})).is_err(),
            "missing path must fail"
        );
    }
}
