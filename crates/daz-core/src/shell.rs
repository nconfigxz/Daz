//! The bundled game shell, written into every fresh session project.
//!
//! The shell gives agent-built games a professional baseline out of the box:
//! an empty state, a fullscreen cover with a backgroundless "Fullscreen"
//! button (browser fullscreen + orientation lock), safe-area padding, and an
//! `window.DazShell` API the live-reload client and the app bridge can talk
//! to. The agent may use it or replace it entirely.

use std::path::Path;

use crate::error::CoreResult;

pub const SHELL_HTML: &str = include_str!("../assets/shell/index.html");
pub const SHELL_JS: &str = include_str!("../assets/shell/daz_shell.js");
pub const SHELL_CSS: &str = include_str!("../assets/shell/daz_shell.css");

/// Write the shell into `dir` (idempotent: never overwrites existing files).
pub fn init_project(dir: &Path) -> CoreResult<()> {
    std::fs::create_dir_all(dir)?;
    let files: [(&str, &str); 3] = [
        ("index.html", SHELL_HTML),
        ("daz_shell.js", SHELL_JS),
        ("daz_shell.css", SHELL_CSS),
    ];
    for (name, content) in files {
        let path = dir.join(name);
        if !path.exists() {
            std::fs::write(path, content)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_is_idempotent_and_writes_all_files() {
        let dir = std::env::temp_dir().join(format!("daz_shell_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        init_project(&dir).unwrap();
        init_project(&dir).unwrap();
        for f in ["index.html", "daz_shell.js", "daz_shell.css"] {
            let p = dir.join(f);
            let meta = std::fs::metadata(&p).unwrap();
            assert!(meta.len() > 0, "{f} must not be empty");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_html_references_shell_js() {
        assert!(SHELL_HTML.contains("daz_shell.js"));
        assert!(SHELL_CSS.contains("safe-area") || SHELL_CSS.contains("env(safe-area"));
        assert!(SHELL_JS.contains("Fullscreen"));
    }
}
