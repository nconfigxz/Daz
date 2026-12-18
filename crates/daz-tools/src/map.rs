//! Auto-maintained project map: a compressed summary of files, entry point
//! and exports injected into the agent's context so it orients instantly
//! without burning tokens on repeated tree listings.

use daz_core::error::CoreResult;

use crate::fs::SessionRoot;

const MAX_EXPORT_LINES: usize = 24;
const MAX_JS_FILES_SCANNED: usize = 40;

pub fn project_map(root: &SessionRoot) -> CoreResult<String> {
    let mut out = String::new();

    match root.entry_point() {
        Some(ep) => out.push_str(&format!("Entry point: {ep}\n")),
        None => out.push_str("Entry point: none yet (no index.html)\n"),
    }

    let size = root.project_size()?;
    out.push_str(&format!("Project size: {} bytes\n\n", size));

    out.push_str("Files:\n");
    out.push_str(&root.tree(4)?);
    out.push('\n');

    // Scan top-level JS/ES module files for exports (cheap heuristic).
    let mut export_lines: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    let walker = walkdir::WalkDir::new(root.path())
        .min_depth(1)
        .max_depth(3)
        .sort_by_file_name();
    for e in walker {
        let Ok(e) = e else { continue };
        if !e.file_type().is_file() || scanned >= MAX_JS_FILES_SCANNED {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        if !(name.ends_with(".js") || name.ends_with(".mjs")) || name.starts_with('.') {
            continue;
        }
        if name == "daz_shell.js" {
            continue;
        }
        scanned += 1;
        if let Ok(bytes) = std::fs::read(e.path()) {
            let text = String::from_utf8_lossy(&bytes);
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with("export ") && export_lines.len() < MAX_EXPORT_LINES {
                    let rel = e
                        .path()
                        .strip_prefix(root.path())
                        .unwrap_or(e.path())
                        .to_string_lossy();
                    let summary: String = t.chars().take(120).collect();
                    export_lines.push(format!("{rel}: {summary}"));
                }
            }
        }
    }
    if !export_lines.is_empty() {
        out.push_str("Exports (top-level JS):\n");
        for l in export_lines {
            out.push_str(&format!("- {l}\n"));
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn map_includes_entry_exports_and_tree() {
        let base = std::env::temp_dir().join(format!("daz_map_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = SessionRoot::new(&base).unwrap();
        fs::write(base.join("index.html"), "<html><body></body></html>").unwrap();
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(
            base.join("src/game.js"),
            "export function start() {}\nexport const W = 800;\n",
        )
        .unwrap();
        let map = project_map(&root).unwrap();
        assert!(map.contains("Entry point: index.html"));
        assert!(map.contains("index.html"));
        assert!(map.contains("src/game.js"));
        assert!(map.contains("export function start"));
        assert!(map.contains("Files:"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn map_handles_empty_project() {
        let base = std::env::temp_dir().join(format!("daz_map_empty_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = SessionRoot::new(&base).unwrap();
        let map = project_map(&root).unwrap();
        assert!(map.contains("none yet"));
        let _ = fs::remove_dir_all(&base);
    }
}
