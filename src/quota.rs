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

/// How a subscription stands against the clock.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pace {
    /// The share of quota left minus the share of time left, in the window
    /// where that is smallest. Above zero the quota outlasts its window, and
    /// what is not used by the reset is lost. Below zero it runs out before
    /// the window does. Zero when nothing is known.
    pub spare: f32,
    /// That window in words: `87% used with 5d to go`.
    pub words: Option<String>,
}

/// How a subscription's quota stands, which gives its figure a colour.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Standing {
    #[default]
    Fine,
    /// At the rate it is used it runs out before its window resets.
    Early,
    /// Used up, or refused until a reset.
    Out,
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

/// Where a window is heading if it goes on being used as it has been since
/// it began: empty before its reset, or with quota left that is then lost.
/// Nothing when it is too early to tell or the window is spent. Early means
/// little time gone and little used: a tenth of a week used in its first
/// two hours is worth saying.
fn heading(window: &Window, now: u64) -> String {
    let length = u64::from(window.minutes) * 60;
    let to_go = window.resets_at.saturating_sub(now);
    let elapsed = length.saturating_sub(to_go) as f32;
    let used = window.used_percent;
    let too_early = elapsed <= 0.0 || (elapsed < 0.05 * length as f32 && used < 10.0);
    if too_early || used >= 99.95 {
        return String::new();
    }
    let by_reset = used * length as f32 / elapsed;
    if by_reset >= 110.0 {
        format!("runs out in ~{}", roughly((100.0 - used) * elapsed / used))
    } else if by_reset <= 90.0 {
        format!("~{:.0}% will go unused", 100.0 - by_reset)
    } else {
        "on pace".to_string()
    }
}

/// A length of time as an estimate deserves: one unit, rounded.
fn roughly(secs: f32) -> String {
    let minutes = (secs / 60.0).round().max(1.0);
    if minutes < 60.0 {
        format!("{minutes:.0}m")
    } else if minutes < 48.0 * 60.0 {
        format!("{:.0}h", minutes / 60.0)
    } else {
        format!("{:.0}d", minutes / 1440.0)
    }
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
        let mut changed = *state != before;
        // One family of the agent's models is at work, so nothing holds for
        // the agent as a whole. A refusal filed under the agent itself came
        // from a model alb could not name, and a lost sign-in is back.
        if let Signal::Working { .. } = signal
            && let Some((whole, _)) = signal.agent().split_once(':')
            && let Some(agent) = self.agents.get_mut(whole)
            && (agent.out_until.is_some() || agent.needs_login)
        {
            agent.out_until = None;
            agent.needs_login = false;
            changed = true;
        }
        changed
    }

    pub fn health(&self, agent: &str, now: u64) -> Health {
        match self.agents.get(agent) {
            Some(state) if state.needs_login => Health::NeedsLogin,
            Some(_) if self.out_until(agent, now).is_some() => Health::Cooling,
            _ => Health::Ok,
        }
    }

    /// True when figures of its own show that this agent, or this family of
    /// an agent's models, has quota left.
    pub fn has_room(&self, agent: &str, now: u64) -> bool {
        self.health(agent, now) == Health::Ok && self.live_windows(agent, now).next().is_some()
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

    /// How the agent stands against the clock, judged by the window in
    /// which it is furthest behind.
    pub fn pace(&self, agent: &str, now: u64) -> Pace {
        if self.health(agent, now) != Health::Ok {
            return Pace { spare: -1.0, words: None };
        }
        self.live_windows(agent, now)
            .filter(|w| w.minutes > 0)
            .map(|w| {
                let to_go = w.resets_at - now;
                let left = 1.0 - w.used_percent / 100.0;
                let time_left = (to_go as f32 / (w.minutes as f32 * 60.0)).clamp(0.0, 1.0);
                Pace {
                    spare: (left - time_left).clamp(-1.0, 1.0),
                    words: Some(format!("{:.0}% used with {} to go", w.used_percent, span(to_go))),
                }
            })
            .min_by(|a, b| a.spare.total_cmp(&b.spare))
            .unwrap_or_default()
    }

    /// How the quota of `agent` stands right now.
    pub fn standing(&self, agent: &str, now: u64) -> Standing {
        let used_up = self.used_percent(agent, now).is_some_and(|used| used >= 100);
        if used_up || self.health(agent, now) == Health::Cooling {
            Standing::Out
        } else if self.live_windows(agent, now).any(|window| heading(window, now).starts_with("runs out")) {
            Standing::Early
        } else {
            Standing::Fine
        }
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
            // The longest a span gets is seven letters: `23h 59m`, `49m 20s`.
            let reset = format!("resets in {}", span(window.resets_at.saturating_sub(now)));
            let row = format!("{label}  {bar}  {:>3.0}%  {reset:<17}  {}", window.used_percent, heading(window, now));
            lines.push(row.trim_end().to_string());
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
    fn an_agent_nothing_is_known_about_is_fine() {
        let q = Quotas::default();
        assert_eq!(q.health("claude", NOW), Health::Ok);
        assert_eq!(q.unavailable("claude", NOW), None);
        assert_eq!(q.used_percent("claude", NOW), None);
        assert_eq!(q.summary("claude", NOW), None);
    }

    #[test]
    fn the_short_form_names_each_window_and_the_figure_is_the_fullest() {
        let q = with(&[usage("codex", &[(300, 91.0, NOW + HOUR), (10080, 15.0, NOW + 100 * HOUR)])]);
        assert_eq!(q.used_percent("codex", NOW), Some(91));
        assert_eq!(q.summary("codex", NOW).as_deref(), Some("5h 91% · wk 15%"));
        assert_eq!(q.health("codex", NOW), Health::Ok);
    }

    #[test]
    fn a_window_that_has_reset_no_longer_counts() {
        let q = with(&[usage("codex", &[(300, 91.0, NOW + HOUR), (10080, 15.0, NOW + 100 * HOUR)])]);
        let later = NOW + 2 * HOUR;
        assert_eq!(q.used_percent("codex", later), Some(15));
        assert_eq!(q.summary("codex", later).as_deref(), Some("wk 15%"));
    }

    #[test]
    fn nothing_known_is_neither_ahead_of_the_clock_nor_behind() {
        assert_eq!(Quotas::default().pace("claude", NOW), Pace { spare: 0.0, words: None });
    }

    #[test]
    fn quota_that_outlasts_its_window_has_some_to_spare() {
        // a week 40% used with one day of seven to go: most of the rest
        // would be lost at the reset
        let q = with(&[usage("codex", &[(10080, 40.0, NOW + 24 * HOUR)])]);
        let pace = q.pace("codex", NOW);
        assert!((pace.spare - (0.60 - 1.0 / 7.0)).abs() < 0.001, "{pace:?}");
        assert_eq!(pace.words.as_deref(), Some("40% used with 1d to go"));
    }

    #[test]
    fn quota_spent_faster_than_the_clock_is_behind() {
        let q = with(&[usage("claude", &[(10080, 87.0, NOW + 5 * 24 * HOUR)])]);
        let pace = q.pace("claude", NOW);
        assert!((pace.spare - (0.13 - 5.0 / 7.0)).abs() < 0.001, "{pace:?}");
        assert_eq!(pace.words.as_deref(), Some("87% used with 5d to go"));
        // the same figure on the last day of the week is on pace
        let q = with(&[usage("claude", &[(10080, 87.0, NOW + 22 * HOUR)])]);
        assert!(q.pace("claude", NOW).spare.abs() < 0.01);
    }

    #[test]
    fn the_tightest_window_sets_the_pace() {
        // the week is fine; the 5-hour window is nearly gone with most of
        // it still to run
        let q = with(&[usage("codex", &[(300, 90.0, NOW + 4 * HOUR), (10080, 15.0, NOW + 6 * 24 * HOUR)])]);
        let pace = q.pace("codex", NOW);
        assert!((pace.spare - (0.10 - 0.8)).abs() < 0.001, "{pace:?}");
        assert_eq!(pace.words.as_deref(), Some("90% used with 4h to go"));
        // once that window has reset only the week counts
        assert_eq!(q.pace("codex", NOW + 5 * HOUR).words.as_deref(), Some("15% used with 5d 19h to go"));
    }

    #[test]
    fn an_agent_that_is_out_has_nothing_to_spare() {
        let q = with(&[limit("claude", Some(NOW + HOUR))]);
        assert_eq!(q.pace("claude", NOW).spare, -1.0);
    }

    #[test]
    fn a_family_that_works_again_clears_what_is_held_against_the_whole_agent() {
        // seen 2026-12-04: agy refused a request on the model it had chosen
        // itself, and alb, not knowing the model, took the whole agent out
        // for three days. Its other family of models answered the next
        // minute and the mark stayed, as a lost sign-in would have.
        let mut q = with(&[limit("agy", Some(NOW + 80 * HOUR))]);
        q.apply(&Signal::LoginNeeded { agent: "agy".into() }, NOW);
        assert!(q.apply(&Signal::Working { agent: "agy:claude".into() }, NOW));
        assert_eq!(q.health("agy", NOW), Health::Ok);
        // what is held against another agent stays
        let mut q = with(&[limit("codex", Some(NOW + HOUR))]);
        q.apply(&Signal::Working { agent: "agy:claude".into() }, NOW);
        assert_eq!(q.health("codex", NOW), Health::Cooling);
    }

    #[test]
    fn a_subscription_stands_fine_early_or_out() {
        let day = 24 * HOUR;
        let week = |used_percent, to_go| Window { minutes: 10_080, used_percent, resets_at: NOW + to_go };
        let usage = |agent: &str, window| Signal::Usage { agent: agent.into(), windows: vec![window] };
        let mut q = with(&[limit("one", Some(NOW + HOUR))]);
        // a fifth used with one day of seven gone: it will not last the week
        q.apply(&usage("claude", week(20.0, 6 * day)), NOW);
        assert_eq!(q.standing("claude", NOW), Standing::Early);
        q.apply(&usage("codex", week(40.0, day)), NOW);
        assert_eq!(q.standing("codex", NOW), Standing::Fine);
        q.apply(&usage("agy:gemini", week(100.0, 3 * day)), NOW);
        assert_eq!(q.standing("agy:gemini", NOW), Standing::Out);
        assert_eq!(q.standing("one", NOW), Standing::Out, "refused, whatever its figures say");
        assert_eq!(q.standing("nobody", NOW), Standing::Fine);
    }

    #[test]
    fn room_is_only_claimed_where_figures_show_it() {
        let mut q = with(&[limit("agy", Some(NOW + 80 * HOUR))]);
        let window = |used_percent| Window { minutes: 300, used_percent, resets_at: NOW + HOUR };
        q.apply(&Signal::Usage { agent: "agy:claude".into(), windows: vec![window(7.0)] }, NOW);
        q.apply(&Signal::Usage { agent: "agy:gemini".into(), windows: vec![window(100.0)] }, NOW);
        assert!(q.has_room("agy:claude", NOW));
        assert!(!q.has_room("agy:gemini", NOW), "used up");
        assert!(!q.has_room("agy:other", NOW), "nothing known");
        assert!(!q.has_room("agy", NOW), "refused");
        assert!(!q.has_room("agy:claude", NOW + 2 * HOUR), "the figures are of a window that is over");
    }

    #[test]
    fn a_limit_takes_the_agent_out_until_its_reset() {
        let q = with(&[limit("claude", Some(NOW + 2 * HOUR + 600))]);
        assert_eq!(q.health("claude", NOW), Health::Cooling);
        assert_eq!(q.unavailable("claude", NOW).as_deref(), Some("is out of quota for another 2h 10m"));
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
            [
                "5h  █████████░░░   75%  resets in 2h 10m   runs out in ~57m",
                "wk  █████░░░░░░░   41%  resets in 4d 4h    on pace",
            ]
        );
        assert_eq!(q.report("claude", NOW), Vec::<String>::new());
    }

    #[test]
    fn what_the_dashboard_says_of_a_window_starts_in_one_column() {
        // seen 2026-12-04: "resets in 49m 20s" is a letter longer than
        // "resets in 6d 20h" and pushed what came after it out of line
        let q = with(&[usage("codex", &[(10080, 87.0, NOW + 5 * 24 * HOUR), (300, 95.0, NOW + 49 * 60 + 20)])]);
        let rows = q.report("codex", NOW);
        assert!(rows[0].contains("resets in 49m 20s"), "{rows:?}");
        let column = |row: &String| row.find("runs out").map(|at| row[..at].chars().count());
        assert!(column(&rows[0]).is_some(), "{rows:?}");
        assert_eq!(column(&rows[0]), column(&rows[1]), "{rows:?}");
    }

    #[test]
    fn the_dashboard_says_where_each_window_is_heading() {
        let day = 24 * HOUR;
        let heading = |used: f32, to_go: u64| {
            let q = with(&[usage("claude", &[(10080, used, NOW + to_go)])]);
            let row = q.report("claude", NOW).pop().unwrap();
            row.split_once("resets in ")
                .unwrap()
                .1
                .split_once("  ")
                .map_or("", |(_, verdict)| verdict.trim())
                .to_string()
        };
        // seen 2026-12-04: 87% of the week gone after two days of seven
        assert_eq!(heading(87.0, 5 * day), "runs out in ~7h");
        // most of a week still there the day before it starts over
        assert_eq!(heading(44.0, day), "~49% will go unused");
        assert_eq!(heading(0.0, day), "~100% will go unused");
        assert_eq!(heading(50.0, 3 * day + 12 * HOUR), "on pace");
        // too early in the window to tell, unless a good part is gone already
        // (seen 2026-12-04: 12% of a week in its first two hours)
        assert_eq!(heading(3.0, 7 * day - HOUR), "");
        assert_eq!(heading(12.0, 7 * day - 2 * HOUR), "runs out in ~15h");
        // nothing to tell once it is spent
        assert_eq!(heading(100.0, 2 * day), "");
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
