//! Agent memory notes: small, user-editable key/value facts the agent is
//! told about compactly at every turn. `PROJECT` is the pseudo-session used
//! for project-wide notes.

use crate::db::Db;
use crate::error::CoreResult;
use crate::ids::SessionId;

pub const PROJECT_SCOPE: &str = "project";

pub struct Memory<'a> {
    db: &'a Db,
}

impl<'a> Memory<'a> {
    pub fn new(db: &'a Db) -> Self {
        Memory { db }
    }

    pub fn set(&self, session: &SessionId, key: &str, value: &str) -> CoreResult<()> {
        self.db.set_note(session, key, value)
    }

    pub fn get(&self, session: &SessionId, key: &str) -> CoreResult<Option<String>> {
        self.db.get_note(session, key)
    }

    pub fn delete(&self, session: &SessionId, key: &str) -> CoreResult<()> {
        self.db.set_note(session, key, "")
    }

    /// Compact rendering injected into the system context each turn.
    pub fn render(&self, session: &SessionId) -> CoreResult<String> {
        let mut out = String::new();
        for (scope, label) in [
            (PROJECT_SCOPE, "Project notes"),
            (session.0.as_str(), "Session notes"),
        ] {
            let notes = self.db.list_notes(&SessionId(scope.to_string()))?;
            let notes: Vec<_> = notes.into_iter().filter(|(_, v)| !v.is_empty()).collect();
            if !notes.is_empty() {
                out.push_str(&format!("{label}:\n"));
                for (k, v) in notes {
                    out.push_str(&format!("- {k}: {v}\n"));
                }
                out.push('\n');
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn renders_project_and_session_notes() {
        let db = Db::open_in_memory().unwrap();
        let m = Memory::new(&db);
        let s = SessionId::new();
        m.set(&SessionId(PROJECT_SCOPE.into()), "art_style", "neon vector")
            .unwrap();
        m.set(&s, "tone", "arcade").unwrap();
        let rendered = m.render(&s).unwrap();
        assert!(rendered.contains("Project notes:"));
        assert!(rendered.contains("art_style: neon vector"));
        assert!(rendered.contains("tone: arcade"));
    }

    #[test]
    fn empty_render_is_empty() {
        let db = Db::open_in_memory().unwrap();
        let m = Memory::new(&db);
        assert!(m.render(&SessionId::new()).unwrap().is_empty());
    }
}
