//! One project memory file, readable by every agent.
//!
//! Claude Code reads `CLAUDE.md`, Codex reads `AGENTS.md`, Gemini and
//! Antigravity read `GEMINI.md`. When a project has one of them, alb links
//! the missing names to it so all agents get the same notes.
//!
//! Rule set on 2026-12-02: a name that already exists is left alone,
//! whatever it is. alb only adds links for names that are missing, and it
//! never writes a memory file of its own.

use std::io;
use std::path::Path;

/// One link to create: `name` in the project root, pointing at `target`
/// (a path relative to the root).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub name: String,
    pub target: String,
}

/// The names each agent looks for in the project root.
const NAMES: [&str; 3] = ["CLAUDE.md", "AGENTS.md", "GEMINI.md"];
/// Files a link may point at, best first. `AGENTS.md` leads because it is
/// the name most tools have settled on.
const TARGETS: [&str; 4] = ["AGENTS.md", "CLAUDE.md", ".claude/CLAUDE.md", "GEMINI.md"];

/// Works out which links are missing. Changes nothing on disk.
pub fn plan_links(root: &Path) -> Vec<Link> {
    // `symlink_metadata` looks at the name itself, so a link counts as
    // existing even when what it points at is gone.
    let exists = |name: &str| std::fs::symlink_metadata(root.join(name)).is_ok();
    let is_real_file = |name: &str| std::fs::symlink_metadata(root.join(name)).is_ok_and(|m| m.file_type().is_file());

    let Some(target) = TARGETS.into_iter().find(|name| is_real_file(name)) else {
        return Vec::new();
    };
    NAMES
        .into_iter()
        .filter(|name| !exists(name))
        // Claude Code also reads .claude/CLAUDE.md; a second copy in the
        // root would make it load the same notes twice.
        .filter(|name| !(*name == "CLAUDE.md" && exists(".claude/CLAUDE.md")))
        .map(|name| Link { name: name.to_string(), target: target.to_string() })
        .collect()
}

/// Creates the links. Returns one line for the status bar, or `None` when
/// there was nothing to do.
pub fn apply_links(root: &Path, links: &[Link]) -> io::Result<Option<String>> {
    let Some(first) = links.first() else { return Ok(None) };
    for link in links {
        std::os::unix::fs::symlink(&link.target, root.join(&link.name))?;
    }
    let names: Vec<&str> = links.iter().map(|l| l.name.as_str()).collect();
    Ok(Some(format!("memory: linked {} to {}", names.join(" and "), first.target)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testdir::TestDir;
    use std::fs;

    fn link(name: &str, target: &str) -> Link {
        Link { name: name.into(), target: target.into() }
    }

    #[test]
    fn missing_names_are_linked_to_the_one_file_that_exists() {
        let dir = TestDir::new("mem");
        fs::write(dir.path().join("AGENTS.md"), "shared notes").unwrap();
        let plan = plan_links(dir.path());
        assert_eq!(plan, [link("CLAUDE.md", "AGENTS.md"), link("GEMINI.md", "AGENTS.md")]);
        let summary = apply_links(dir.path(), &plan).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap(), "shared notes");
        assert_eq!(fs::read_to_string(dir.path().join("GEMINI.md")).unwrap(), "shared notes");
        assert_eq!(summary.as_deref(), Some("memory: linked CLAUDE.md and GEMINI.md to AGENTS.md"));
        assert_eq!(plan_links(dir.path()), [], "a second run has nothing left to do");
    }

    #[test]
    fn a_lone_claude_file_becomes_the_shared_one() {
        let dir = TestDir::new("mem");
        fs::write(dir.path().join("CLAUDE.md"), "claude notes").unwrap();
        assert_eq!(plan_links(dir.path()), [link("AGENTS.md", "CLAUDE.md"), link("GEMINI.md", "CLAUDE.md")]);
    }

    #[test]
    fn separate_existing_files_are_left_exactly_as_they_are() {
        let dir = TestDir::new("mem");
        fs::write(dir.path().join("CLAUDE.md"), "for claude").unwrap();
        fs::write(dir.path().join("AGENTS.md"), "for codex").unwrap();
        let plan = plan_links(dir.path());
        assert_eq!(plan, [link("GEMINI.md", "AGENTS.md")]);
        apply_links(dir.path(), &plan).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap(), "for claude");
        assert_eq!(fs::read_to_string(dir.path().join("AGENTS.md")).unwrap(), "for codex");
        assert!(!fs::symlink_metadata(dir.path().join("CLAUDE.md")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn nothing_is_created_when_the_project_has_no_memory_file() {
        let dir = TestDir::new("mem");
        assert_eq!(plan_links(dir.path()), []);
        assert_eq!(apply_links(dir.path(), &[]).unwrap(), None);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn nothing_is_planned_when_all_three_exist() {
        let dir = TestDir::new("mem");
        for name in ["CLAUDE.md", "AGENTS.md", "GEMINI.md"] {
            fs::write(dir.path().join(name), name).unwrap();
        }
        assert_eq!(plan_links(dir.path()), []);
    }

    #[test]
    fn claude_memory_in_the_dot_claude_folder_counts_as_present() {
        let dir = TestDir::new("mem");
        fs::create_dir_all(dir.path().join(".claude")).unwrap();
        fs::write(dir.path().join(".claude/CLAUDE.md"), "hidden notes").unwrap();
        let plan = plan_links(dir.path());
        // no CLAUDE.md in the root: claude would then load its notes twice
        assert_eq!(plan, [link("AGENTS.md", ".claude/CLAUDE.md"), link("GEMINI.md", ".claude/CLAUDE.md")]);
        apply_links(dir.path(), &plan).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("AGENTS.md")).unwrap(), "hidden notes");
    }

    #[test]
    fn an_existing_link_is_never_replaced_even_when_broken() {
        let dir = TestDir::new("mem");
        fs::write(dir.path().join("AGENTS.md"), "notes").unwrap();
        std::os::unix::fs::symlink("gone.md", dir.path().join("CLAUDE.md")).unwrap();
        assert_eq!(plan_links(dir.path()), [link("GEMINI.md", "AGENTS.md")]);
    }

    #[test]
    fn links_are_never_pointed_at_another_link() {
        let dir = TestDir::new("mem");
        fs::write(dir.path().join("GEMINI.md"), "real file").unwrap();
        std::os::unix::fs::symlink("GEMINI.md", dir.path().join("AGENTS.md")).unwrap();
        assert_eq!(plan_links(dir.path()), [link("CLAUDE.md", "GEMINI.md")]);
    }
}
