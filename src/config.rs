//! Which agent programs alb runs, read from `~/.alb/config.toml`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::router::{Candidate, Router};

/// One vendor program shown as a tab.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentSpec {
    /// Tab label, also used after `@` in the prompt bar.
    pub name: String,
    /// Program to run. Must be the vendor's own program.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Which vendor's CLI an agent is, worked out from the program name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentKind {
    Claude,
    Codex,
    Agy,
    Gemini,
    Other,
}

impl AgentSpec {
    pub fn kind(&self) -> AgentKind {
        match Path::new(&self.command).file_name().and_then(|name| name.to_str()) {
            Some("claude") => AgentKind::Claude,
            Some("codex") => AgentKind::Codex,
            Some("agy") => AgentKind::Agy,
            Some("gemini") => AgentKind::Gemini,
            _ => AgentKind::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub agents: Vec<AgentSpec>,
    /// Capture the mouse so the wheel scrolls the pane.
    pub mouse: bool,
    /// Lines of history kept per pane.
    pub scrollback: usize,
    /// Keep a shared transcript and state file, and link the project's
    /// memory file under the names each agent reads.
    pub memory: bool,
    /// Which agent and model each kind of task goes to.
    pub router: Router,
    /// Read Claude Code's own usage figures through its status line, which
    /// then shows them under Claude's input box.
    pub claude_usage: bool,
    /// Typing goes to alb, which picks the agent and model for every
    /// message. Off: typing goes to the agent on screen, and alb chooses
    /// only for what is typed after ctrl+\.
    pub auto: bool,
}

impl Default for Config {
    fn default() -> Self {
        let agent = |name: &str| AgentSpec {
            name: name.to_string(),
            command: name.to_string(),
            args: Vec::new(),
            env: BTreeMap::new(),
        };
        Config {
            agents: vec![agent("claude"), agent("codex"), agent("agy")],
            mouse: true,
            scrollback: 10_000,
            memory: true,
            router: Router::default(),
            claude_usage: true,
            auto: true,
        }
    }
}

/// The file as written. Missing keys fall back to the defaults.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default, rename = "agent")]
    agents: Vec<AgentSpec>,
    mouse: Option<bool>,
    scrollback: Option<usize>,
    memory: Option<bool>,
    claude_usage: Option<bool>,
    auto: Option<bool>,
    #[serde(default)]
    routes: FileRoutes,
    #[serde(default)]
    rules: FileRules,
}

/// `[routes]`: ordered choices per kind of task, each `agent` or `agent:model`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRoutes {
    plan: Option<Vec<String>>,
    build: Option<Vec<String>>,
    routine: Option<Vec<String>>,
    #[serde(rename = "loop")]
    looped: Option<Vec<String>>,
}

/// `[rules]`: words that mark a task as planning or routine.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRules {
    plan: Option<Vec<String>>,
    routine: Option<Vec<String>>,
}

impl Config {
    pub fn from_toml(src: &str) -> Result<Config> {
        let file: FileConfig = toml::from_str(src)?;
        let defaults = Config::default();

        for (i, agent) in file.agents.iter().enumerate() {
            let name_ok = !agent.name.is_empty()
                && agent.name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
            if !name_ok {
                bail!("agent name {:?} must be lowercase letters, digits, - or _", agent.name);
            }
            if agent.command.trim().is_empty() {
                bail!("agent {:?} has an empty command", agent.name);
            }
            if file.agents[..i].iter().any(|a| a.name == agent.name) {
                bail!("agent name {:?} is used more than once", agent.name);
            }
        }

        let agents = if file.agents.is_empty() { defaults.agents } else { file.agents };
        let names: Vec<String> = agents.iter().map(|agent| agent.name.clone()).collect();

        let route = |kind: &str, entries: Vec<String>| -> Result<Vec<Candidate>> {
            entries
                .iter()
                .map(|entry| {
                    let candidate = Candidate::parse(entry)?;
                    if !names.contains(&candidate.agent) {
                        bail!("route `{kind}` names agent {:?}, which is not configured", candidate.agent);
                    }
                    Ok(candidate)
                })
                .collect()
        };
        let mut router = Router::default();
        if let Some(entries) = file.routes.plan {
            router.plan = route("plan", entries)?;
        }
        if let Some(entries) = file.routes.build {
            router.build = route("build", entries)?;
        }
        if let Some(entries) = file.routes.routine {
            router.routine = route("routine", entries)?;
        }
        if let Some(entries) = file.routes.looped {
            router.looped = route("loop", entries)?;
        }
        if let Some(words) = file.rules.plan {
            router.plan_words = words;
        }
        if let Some(words) = file.rules.routine {
            router.routine_words = words;
        }

        Ok(Config {
            router: router.for_agents(&names),
            agents,
            mouse: file.mouse.unwrap_or(defaults.mouse),
            scrollback: file.scrollback.unwrap_or(defaults.scrollback),
            memory: file.memory.unwrap_or(defaults.memory),
            claude_usage: file.claude_usage.unwrap_or(defaults.claude_usage),
            auto: file.auto.unwrap_or(defaults.auto),
        })
    }

    /// Reads `path` when given, else `~/.alb/config.toml`. A missing default
    /// file means the built-in defaults; a missing explicit file is an error.
    pub fn load(path: Option<&Path>) -> Result<Config> {
        let (path, explicit) = match path {
            Some(p) => (p.to_path_buf(), true),
            None => match Self::default_path() {
                Some(p) => (p, false),
                None => return Ok(Config::default()),
            },
        };
        match std::fs::read_to_string(&path) {
            Ok(src) => Self::from_toml(&src).with_context(|| format!("in {}", path.display())),
            Err(e) if !explicit && e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read config file {}", path.display())),
        }
    }

    pub fn default_path() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".alb").join("config.toml"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_three_official_clis_in_tab_order() {
        let cfg = Config::default();
        let names: Vec<_> = cfg.agents.iter().map(|a| (a.name.as_str(), a.command.as_str())).collect();
        assert_eq!(names, [("claude", "claude"), ("codex", "codex"), ("agy", "agy")]);
        assert!(cfg.mouse);
        assert_eq!(cfg.scrollback, 10_000);
    }

    #[test]
    fn agent_kind_comes_from_the_program_name_whatever_its_folder() {
        let spec =
            |command: &str| AgentSpec { name: "a".into(), command: command.into(), args: vec![], env: BTreeMap::new() };
        assert_eq!(spec("claude").kind(), AgentKind::Claude);
        assert_eq!(spec("/opt/homebrew/bin/codex").kind(), AgentKind::Codex);
        assert_eq!(spec("/Users/x/.local/bin/agy").kind(), AgentKind::Agy);
        assert_eq!(spec("gemini").kind(), AgentKind::Gemini);
        assert_eq!(spec("/bin/bash").kind(), AgentKind::Other);
    }

    #[test]
    fn default_routes_are_the_built_in_ones() {
        assert_eq!(Config::default().router, Router::default());
        assert_eq!(Config::from_toml("").unwrap().router, Router::default());
    }

    #[test]
    fn routes_and_keywords_can_be_set_in_the_file() {
        let cfg = Config::from_toml(
            r#"
            [routes]
            build = ["codex", "claude:sonnet"]

            [rules]
            plan = ["think about"]
            "#,
        )
        .unwrap();
        let build: Vec<String> = cfg.router.build.iter().map(|c| c.label()).collect();
        assert_eq!(build, ["codex", "claude·sonnet"]);
        assert_eq!(cfg.router.plan, Router::default().plan, "routes that are not set keep their defaults");
        assert_eq!(cfg.router.plan_words, ["think about"]);
        assert_eq!(cfg.router.routine_words, Router::default().routine_words);
    }

    #[test]
    fn the_loop_route_can_be_set_in_the_file() {
        let cfg = Config::from_toml("[routes]\nloop = [\"codex\"]\n").unwrap();
        let looped: Vec<String> = cfg.router.looped.iter().map(|c| c.label()).collect();
        assert_eq!(looped, ["codex"]);
    }

    #[test]
    fn a_route_to_an_agent_that_is_not_configured_is_an_error() {
        let err = Config::from_toml("[routes]\nbuild = [\"cursor:fast\"]\n").unwrap_err();
        assert!(err.to_string().contains("cursor"), "{err}");
    }

    #[test]
    fn built_in_routes_shrink_to_the_agents_that_are_configured() {
        let cfg = Config::from_toml("[[agent]]\nname = \"codex\"\ncommand = \"codex\"\n").unwrap();
        let build: Vec<String> = cfg.router.build.iter().map(|c| c.label()).collect();
        assert_eq!(build, ["codex"]);
    }

    #[test]
    fn claude_usage_capture_is_on_unless_switched_off() {
        assert!(Config::default().claude_usage);
        assert!(!Config::from_toml("claude_usage = false").unwrap().claude_usage);
    }

    #[test]
    fn typing_goes_through_alb_unless_switched_off() {
        assert!(Config::default().auto);
        assert!(!Config::from_toml("auto = false").unwrap().auto);
    }

    #[test]
    fn memory_layer_is_on_unless_switched_off() {
        assert!(Config::default().memory);
        assert!(!Config::from_toml("memory = false").unwrap().memory);
    }

    #[test]
    fn empty_file_gives_defaults() {
        assert_eq!(Config::from_toml("").unwrap(), Config::default());
    }

    #[test]
    fn agents_in_the_file_replace_the_defaults() {
        let cfg = Config::from_toml(
            r#"
            mouse = false
            scrollback = 500

            [[agent]]
            name = "claude"
            command = "claude"
            args = ["--model", "sonnet"]

            [[agent]]
            name = "gemini"
            command = "/opt/homebrew/bin/gemini"
            env = { NO_COLOR = "1" }
            "#,
        )
        .unwrap();
        assert_eq!(cfg.agents.len(), 2);
        assert_eq!(cfg.agents[0].args, ["--model", "sonnet"]);
        assert_eq!(cfg.agents[1].env.get("NO_COLOR").map(String::as_str), Some("1"));
        assert!(!cfg.mouse);
        assert_eq!(cfg.scrollback, 500);
    }

    #[test]
    fn duplicate_agent_names_are_rejected() {
        let err =
            Config::from_toml("[[agent]]\nname = \"a\"\ncommand = \"x\"\n[[agent]]\nname = \"a\"\ncommand = \"y\"\n")
                .unwrap_err();
        assert!(err.to_string().contains("more than once"), "{err}");
    }

    #[test]
    fn agent_names_must_be_usable_after_an_at_sign() {
        let err = Config::from_toml("[[agent]]\nname = \"my agent\"\ncommand = \"x\"\n").unwrap_err();
        assert!(err.to_string().contains("my agent"), "{err}");
    }

    #[test]
    fn unknown_keys_are_rejected_so_typos_are_noticed() {
        assert!(Config::from_toml("mose = true").is_err());
    }

    #[test]
    fn explicit_path_that_does_not_exist_is_an_error() {
        let err = Config::load(Some(Path::new("/nonexistent/alb.toml"))).unwrap_err();
        assert!(err.to_string().contains("/nonexistent/alb.toml"), "{err}");
    }

    #[test]
    fn explicit_path_is_read() {
        let dir = std::env::temp_dir().join(format!("alb-config-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        std::fs::write(&file, "[[agent]]\nname = \"sh\"\ncommand = \"/bin/sh\"\n").unwrap();
        let cfg = Config::load(Some(&file)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(cfg.agents[0].command, "/bin/sh");
    }
}
