//! What alb knows about each subscription: how much of each usage window
//! is spent, and whether the agent is out until a reset or needs a login.
//!
//! Everything here comes from what the official CLIs write to their own
//! logs or print on screen. alb never asks a vendor for quota itself.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// One usage window of a subscription, for example the 5-hour one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// Length of the window: 300 for five hours, 10080 for a week.
    pub minutes: u32,
    pub used_percent: f32,
    /// Seconds since 1970 at which the window starts over.
    pub resets_at: u64,
}

/// Something learned about an agent's subscription.
#[derive(Clone, Debug, PartialEq)]
pub enum Signal {
    /// How full its usage windows are.
    Usage { agent: String, windows: Vec<Window> },
    /// A request was refused because a limit is reached.
    LimitHit { agent: String, resets_at: Option<u64>, what: String },
    /// A request was refused because the login is no longer valid.
    LoginNeeded { agent: String },
    /// A normal reply arrived, so whatever was wrong before is over.
    Working { agent: String },
}

impl Signal {
    /// The same news filed under another name, for an agent whose quota is
    /// counted per family of models.
    pub fn readdressed(&self, to: String) -> Signal {
        let mut copy = self.clone();
        match &mut copy {
            Signal::Usage { agent, .. }
            | Signal::LimitHit { agent, .. }
            | Signal::LoginNeeded { agent }
            | Signal::Working { agent } => *agent = to,
        }
        copy
    }

    pub fn agent(&self) -> &str {
        match self {
            Signal::Usage { agent, .. }
            | Signal::LimitHit { agent, .. }
            | Signal::LoginNeeded { agent }
            | Signal::Working { agent } => agent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Ok,
    /// Out of quota until a reset.
    Cooling,
    NeedsLogin,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct AgentState {
    #[serde(default)]
    windows: Vec<Window>,
    /// Out of quota until this moment.
    #[serde(default)]
    out_until: Option<u64>,
    #[serde(default)]
    needs_login: bool,
}

/// How long an agent is left alone when it reports a limit without saying
/// when the limit resets.
pub const UNKNOWN_RESET_SECS: u64 = 30 * 60;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Quotas {
    #[serde(default)]
    agents: BTreeMap<String, AgentState>,
}

impl Quotas {
    /// Reads the saved state. A missing or unreadable file is an empty state.
    pub fn load(path: &Path) -> Quotas {
        std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        // Written beside the file and moved into place, so a crash halfway
        // never leaves a half-written state.
        let draft = path.with_extension("json.tmp");
        std::fs::write(&draft, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(draft, path)
    }

    /// Takes in a signal. Returns true when anything changed.
    pub fn apply(&mut self, signal: &Signal, now: u64) -> bool {
        let state = self.agents.entry(signal.agent().to_string()).or_default();
        let before = state.clone();
        match signal {
            Signal::Usage { windows, .. } => state.windows = windows.clone(),
            Signal::LimitHit { resets_at, .. } => {
                // Some CLIs report "limit reached" and the reset time in
                // separate places; a window known to be full fills the gap.
                let full_window = state
                    .windows
                    .iter()
                    .filter(|w| w.resets_at > now && w.used_percent >= 99.0)
                    .map(|w| w.resets_at)
                    .max();
                let until = resets_at.filter(|at| *at > now).or(full_window).unwrap_or(now + UNKNOWN_RESET_SECS);
                state.out_until = Some(until);
            }
            Signal::LoginNeeded { .. } => state.needs_login = true,
            Signal::Working { .. } => {
                state.out_until = None;
                state.needs_login = false;
            }
        }
        *state != before
    }

    pub fn health(&self, agent: &str, now: u64) -> Health {
        match self.agents.get(agent) {
            Some(state) if state.needs_login => Health::NeedsLogin,
            Some(_) if self.out_until(agent, now).is_some() => Health::Cooling,
            _ => Health::Ok,
        }
    }

    /// Why the agent cannot take work right now, or `None` when it can.
    pub fn unavailable(&self, agent: &str, now: u64) -> Option<String> {
        match self.health(agent, now) {
            Health::Ok => None,
            Health::NeedsLogin => Some("needs you to sign in again".to_string()),
            Health::Cooling => {
                let until = self.out_until(agent, now)?;
                Some(format!("is out of quota for another {}", span(until.saturating_sub(now))))
            }
        }
    }

    /// Until when the agent is out: a refused request said so, or a window
    /// is reported as used up.
    fn out_until(&self, agent: &str, now: u64) -> Option<u64> {
        let refused = self.agents.get(agent)?.out_until.filter(|until| *until > now);
        let used_up = self.live_windows(agent, now).filter(|w| w.used_percent >= 99.95).map(|w| w.resets_at).max();
        refused.max(used_up)
    }

    /// How much of the fullest window is spent, as a whole percentage, or
    /// `None` when nothing is known.
    pub fn used_percent(&self, agent: &str, now: u64) -> Option<u8> {
        self.live_windows(agent, now)
            .map(|w| w.used_percent)
            .reduce(f32::max)
            .map(|used| used.round().clamp(0.0, 100.0) as u8)
    }

    fn live_windows(&self, agent: &str, now: u64) -> impl Iterator<Item = &Window> {
        self.agents.get(agent).into_iter().flat_map(|state| &state.windows).filter(move |w| w.resets_at > now)
    }

    /// The share of quota left, from 0 to 1, in the fullest window that has
    /// not reset yet. 1 when nothing is known.
    pub fn remaining(&self, agent: &str, now: u64) -> f32 {
        if self.health(agent, now) != Health::Ok {
            return 0.0;
        }
        let fullest = self.live_windows(agent, now).map(|w| w.used_percent).fold(0.0, f32::max);
        (1.0 - fullest / 100.0).clamp(0.0, 1.0)
    }

    /// The usage windows in short form, `5h 78% · wk 31%`, or `None`.
    pub fn summary(&self, agent: &str, now: u64) -> Option<String> {
        let mut windows: Vec<&Window> = self.live_windows(agent, now).collect();
        windows.sort_by_key(|w| w.minutes);
        let parts: Vec<String> = windows
            .iter()
            .map(|w| {
                let label = match w.minutes {
                    300 => "5h".to_string(),
                    1440 => "day".to_string(),
                    10080 => "wk".to_string(),
                    other => format!("{other}m"),
                };
                format!("{label} {:.0}%", w.used_percent)
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    /// Lines for the usage dashboard: one per window, or what is wrong.
    pub fn report(&self, agent: &str, now: u64) -> Vec<String> {
        let mut lines = Vec::new();
        match self.health(agent, now) {
            Health::NeedsLogin => return vec!["needs you to sign in again".to_string()],
            Health::Cooling => {
                let until = self.out_until(agent, now).unwrap_or(now);
                lines.push(format!("out of quota for another {}", span(until.saturating_sub(now))));
            }
            Health::Ok => {}
        }
        let mut windows: Vec<&Window> = self.live_windows(agent, now).collect();
        windows.sort_by_key(|w| w.minutes);
        for window in windows {
            let label = match window.minutes {
                300 => "5h".to_string(),
                1440 => "dy".to_string(),
                10080 => "wk".to_string(),
                other => format!("{other}m"),
            };
            const CELLS: usize = 12;
            let filled = ((window.used_percent / 100.0 * CELLS as f32).round() as usize).min(CELLS);
            let bar = "█".repeat(filled) + &"░".repeat(CELLS - filled);
            let left = span(window.resets_at.saturating_sub(now));
            lines.push(format!("{label}  {bar}  {:.0}%  resets in {left}", window.used_percent));
        }
        lines
    }

    /// The families of models this agent's quota is kept under, if any:
    /// `gemini` and `claude` for an agent filed as `agy:gemini`, `agy:claude`.
    pub fn families(&self, agent: &str) -> Vec<String> {
        let prefix = format!("{agent}:");
        self.agents.keys().filter_map(|name| name.strip_prefix(&prefix)).map(str::to_string).collect()
    }

    /// The next moment at which an agent that is out comes back.
    pub fn next_return(&self, now: u64) -> Option<u64> {
        self.agents.keys().filter_map(|agent| self.out_until(agent, now)).min()
    }
}

/// A length of time in the largest two units: `2h 10m`, `5d 13h`, `45s`.
pub fn span(secs: u64) -> String {
    let units = [(secs / 86_400, "d"), (secs % 86_400 / 3_600, "h"), (secs % 3_600 / 60, "m"), (secs % 60, "s")];
    let first = units.iter().position(|(amount, _)| *amount > 0).unwrap_or(units.len() - 1);
    units[first..]
        .iter()
        .take(2)
        .filter(|(amount, _)| *amount > 0 || first == units.len() - 1)
        .map(|(amount, unit)| format!("{amount}{unit}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::testdir::TestDir;

    const NOW: u64 = 1_800_000_000;
    const HOUR: u64 = 3600;

    fn usage(agent: &str, windows: &[(u32, f32, u64)]) -> Signal {
        Signal::Usage {
            agent: agent.into(),
            windows: windows
                .iter()
                .map(|&(minutes, used_percent, resets_at)| Window { minutes, used_percent, resets_at })
                .collect(),
        }
    }
    fn limit(agent: &str, resets_at: Option<u64>) -> Signal {
        Signal::LimitHit { agent: agent.into(), resets_at, what: "limit".into() }
    }
    fn with(signals: &[Signal]) -> Quotas {
        let mut q = Quotas::default();
        for s in signals {
            q.apply(s, NOW);
        }
        q
    }

    #[test]
    fn an_agent_nothing_is_known_about_is_fine_and_full() {
        let q = Quotas::default();
        assert_eq!(q.health("claude", NOW), Health::Ok);
        assert_eq!(q.unavailable("claude", NOW), None);
        assert_eq!(q.remaining("claude", NOW), 1.0);
        assert_eq!(q.summary("claude", NOW), None);
    }

    #[test]
    fn remaining_follows_the_fullest_window() {
        let q = with(&[usage("codex", &[(300, 91.0, NOW + HOUR), (10080, 15.0, NOW + 100 * HOUR)])]);
        assert!((q.remaining("codex", NOW) - 0.09).abs() < 0.001);
        assert_eq!(q.summary("codex", NOW).as_deref(), Some("5h 91% · wk 15%"));
        assert_eq!(q.health("codex", NOW), Health::Ok);
    }

    #[test]
    fn a_window_that_has_reset_no_longer_counts() {
        let q = with(&[usage("codex", &[(300, 91.0, NOW + HOUR), (10080, 15.0, NOW + 100 * HOUR)])]);
        let later = NOW + 2 * HOUR;
        assert!((q.remaining("codex", later) - 0.85).abs() < 0.001);
        assert_eq!(q.summary("codex", later).as_deref(), Some("wk 15%"));
    }

    #[test]
    fn a_limit_takes_the_agent_out_until_its_reset() {
        let q = with(&[limit("claude", Some(NOW + 2 * HOUR + 600))]);
        assert_eq!(q.health("claude", NOW), Health::Cooling);
        assert_eq!(q.unavailable("claude", NOW).as_deref(), Some("is out of quota for another 2h 10m"));
        assert_eq!(q.remaining("claude", NOW), 0.0);
        assert_eq!(q.next_return(NOW), Some(NOW + 2 * HOUR + 600));

        let after = NOW + 3 * HOUR;
        assert_eq!(q.health("claude", after), Health::Ok);
        assert_eq!(q.unavailable("claude", after), None);
        assert_eq!(q.next_return(after), None);
    }

    #[test]
    fn a_window_reported_as_used_up_takes_the_agent_out_until_it_resets() {
        // agy's usage command says "0% remaining" without any request failing
        let q = with(&[usage("agy:gemini", &[(10080, 100.0, NOW + 5 * 24 * HOUR)])]);
        assert_eq!(q.health("agy:gemini", NOW), Health::Cooling);
        assert_eq!(q.unavailable("agy:gemini", NOW).as_deref(), Some("is out of quota for another 5d"));
        assert_eq!(q.next_return(NOW), Some(NOW + 5 * 24 * HOUR));
        assert_eq!(q.health("agy:gemini", NOW + 6 * 24 * HOUR), Health::Ok);
    }

    #[test]
    fn the_dashboard_gets_one_line_per_window_with_a_bar_and_the_time_to_reset() {
        let q = with(&[usage("codex", &[(10080, 41.0, NOW + 100 * HOUR), (300, 75.0, NOW + 2 * HOUR + 600)])]);
        assert_eq!(
            q.report("codex", NOW),
            ["5h  █████████░░░  75%  resets in 2h 10m", "wk  █████░░░░░░░  41%  resets in 4d 4h"]
        );
        assert_eq!(q.report("claude", NOW), Vec::<String>::new());
    }

    #[test]
    fn the_dashboard_says_when_an_agent_is_out_or_needs_a_login() {
        let q = with(&[limit("claude", Some(NOW + HOUR)), Signal::LoginNeeded { agent: "codex".into() }]);
        assert_eq!(q.report("claude", NOW), ["out of quota for another 1h"]);
        assert_eq!(q.report("codex", NOW), ["needs you to sign in again"]);
    }

    #[test]
    fn families_of_an_agent_are_listed() {
        let q = with(&[
            usage("agy:gemini", &[(10080, 100.0, NOW + HOUR)]),
            usage("agy:claude", &[(300, 52.0, NOW + HOUR)]),
            usage("agyx", &[]),
        ]);
        assert_eq!(q.families("agy"), ["claude", "gemini"]);
        assert_eq!(q.families("codex"), Vec::<String>::new());
    }

    #[test]
    fn a_limit_without_a_reset_time_uses_the_full_window_when_one_is_known() {
        // codex says "usage limit" in one record and gives the reset in another
        let q = with(&[
            usage("codex", &[(300, 100.0, NOW + 3 * HOUR), (10080, 40.0, NOW + 90 * HOUR)]),
            limit("codex", None),
        ]);
        assert_eq!(q.next_return(NOW), Some(NOW + 3 * HOUR));
    }

    #[test]
    fn a_limit_with_no_reset_known_at_all_is_retried_after_half_an_hour() {
        let q = with(&[limit("agy", None)]);
        assert_eq!(q.next_return(NOW), Some(NOW + UNKNOWN_RESET_SECS));
    }

    #[test]
    fn a_normal_reply_ends_a_limit_and_a_login_problem() {
        let mut q = with(&[limit("claude", Some(NOW + HOUR)), Signal::LoginNeeded { agent: "codex".into() }]);
        assert_eq!(q.health("codex", NOW), Health::NeedsLogin);
        assert_eq!(q.unavailable("codex", NOW).as_deref(), Some("needs you to sign in again"));
        assert!(q.apply(&Signal::Working { agent: "claude".into() }, NOW));
        assert!(q.apply(&Signal::Working { agent: "codex".into() }, NOW));
        assert_eq!(q.health("claude", NOW), Health::Ok);
        assert_eq!(q.health("codex", NOW), Health::Ok);
        assert!(!q.apply(&Signal::Working { agent: "codex".into() }, NOW), "nothing left to change");
    }

    #[test]
    fn state_survives_a_restart() {
        let dir = TestDir::new("quota");
        let file = dir.path().join("deep/state.json");
        let q = with(&[limit("claude", Some(NOW + HOUR)), usage("codex", &[(300, 22.0, NOW + HOUR)])]);
        q.save(&file).unwrap();
        assert_eq!(Quotas::load(&file), q);
    }

    #[test]
    fn a_missing_or_broken_state_file_is_an_empty_state() {
        let dir = TestDir::new("quota");
        assert_eq!(Quotas::load(&dir.path().join("none.json")), Quotas::default());
        std::fs::write(dir.path().join("bad.json"), "{not json").unwrap();
        assert_eq!(Quotas::load(&dir.path().join("bad.json")), Quotas::default());
    }

    #[test]
    fn spans_are_given_in_their_two_largest_units() {
        assert_eq!(span(45), "45s");
        assert_eq!(span(600), "10m");
        assert_eq!(span(2 * HOUR + 600), "2h 10m");
        assert_eq!(span(133 * HOUR + 16 * 60 + 4), "5d 13h");
        assert_eq!(span(2 * HOUR), "2h");
    }
}
