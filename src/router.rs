//! Decides which agent and model get a new task.
//!
//! Stage 3 version: the kind of task is read from its wording, and each kind
//! has an ordered list of choices. The first one that can run wins. Quota
//! is not weighed yet; that arrives with the quota tracker.

use anyhow::{Result, bail};

/// What kind of work a task is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskType {
    /// Thinking before doing: design, architecture, approach.
    Plan,
    /// Changing the project.
    Build,
    /// Small, mechanical or read-only.
    Routine,
    /// Run unattended on a timer. Never chosen from wording, only by `/loop`.
    Loop,
}

impl TaskType {
    pub fn label(self) -> &'static str {
        match self {
            TaskType::Plan => "plan",
            TaskType::Build => "build",
            TaskType::Routine => "routine",
            TaskType::Loop => "loop",
        }
    }
}

/// One way to run a task: an agent, and the model to ask it for. Without a
/// model the agent uses whatever it is set to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub agent: String,
    pub model: Option<String>,
}

impl Candidate {
    /// Reads `agent` or `agent:model`.
    pub fn parse(text: &str) -> Result<Candidate> {
        let (agent, model) = match text.split_once(':') {
            Some((agent, model)) => (agent.trim(), Some(model.trim())),
            None => (text.trim(), None),
        };
        if agent.is_empty() || model == Some("") {
            bail!("a route entry is `agent` or `agent:model`, got {text:?}");
        }
        Ok(Candidate { agent: agent.to_string(), model: model.map(str::to_string) })
    }

    /// `claude·sonnet`, or just `codex`.
    pub fn label(&self) -> String {
        match &self.model {
            Some(model) => format!("{}·{model}", self.agent),
            None => self.agent.clone(),
        }
    }
}

/// Things that narrow the choice for one task.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ask<'a> {
    /// `/pin`: every task goes to this agent until `/unpin`.
    pub pin: Option<&'a str>,
    /// `@agent` in front of the task.
    pub agent: Option<&'a str>,
    /// `@model` in front of the task, for example `@fable`.
    pub model: Option<&'a str>,
    /// The agent that already holds the context (for building a plan it
    /// just wrote). Chosen when it can do the task at all.
    pub prefer: Option<&'a str>,
    /// The agent the conversation on screen is with. A message stays there
    /// while that agent has a comfortable amount of quota, and is free to
    /// go elsewhere once it runs low.
    pub stay: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub candidate: Candidate,
    /// Why, in a few words, for the status line.
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Router {
    pub plan: Vec<Candidate>,
    pub build: Vec<Candidate>,
    pub routine: Vec<Candidate>,
    /// For background loops, run headless.
    pub looped: Vec<Candidate>,
    /// Words and phrases that mark a task as planning.
    pub plan_words: Vec<String>,
    /// Words and phrases that mark a task as routine.
    pub routine_words: Vec<String>,
}

impl Default for Router {
    /// The defaults (2026-12-02): Claude first, then the same Claude model
    /// through agy, then the other vendors.
    ///
    /// agy offers Claude Opus and Sonnet but neither Fable nor Haiku, so
    /// Opus stands in for planning and its small Gemini model for routine
    /// work. Codex entries carry no model: its model names say nothing about
    /// size, so it runs on whatever the user has it set to.
    fn default() -> Self {
        let list = |entries: &[&str]| -> Vec<Candidate> {
            entries.iter().map(|entry| Candidate::parse(entry).expect("built-in routes are well formed")).collect()
        };
        let words = |entries: &[&str]| entries.iter().map(|word| word.to_string()).collect();
        Router {
            plan: list(&["claude:fable", "agy:claude-opus-5-5-high", "agy:gemini-4-neon-high", "codex"]),
            build: list(&["claude:sonnet", "agy:claude-sonnet-5-5-medium", "codex", "agy:gemini-4-neon-medium"]),
            routine: list(&["claude:haiku", "agy:gemini-4-hydrogen-low", "codex"]),
            looped: list(&["claude:sonnet", "codex", "agy:gemini-4-neon-medium"]),
            plan_words: words(&[
                "plan",
                "design",
                "redesign",
                "architect",
                "architecture",
                "approach",
                "strategy",
                "proposal",
                "propose",
                "spec",
                "rfc",
                "roadmap",
                "brainstorm",
                "trade-off",
                "trade-offs",
                "tradeoffs",
                "how should",
                "how would",
                "outline",
                "options for",
            ]),
            routine_words: words(&[
                "typo",
                "rename",
                "reformat",
                "format the",
                "lint",
                "bump",
                "changelog",
                "commit",
                "git status",
                "git log",
                "run the tests",
                "run tests",
                "explain",
                "what is",
                "what does",
                "what are",
                "where is",
                "summarize",
                "summarise",
            ]),
        }
    }
}

/// True when `phrase` appears in `text` as whole words.
fn has_phrase(text: &str, phrase: &str) -> bool {
    has_phrase_where(text, phrase, |_| true)
}

/// True when `phrase` appears in `text` as whole words at a place where
/// `accept` approves of the text in front of it.
fn has_phrase_where(text: &str, phrase: &str, accept: impl Fn(&str) -> bool) -> bool {
    let edge = |c: Option<char>| c.is_none_or(|c| !c.is_alphanumeric());
    text.match_indices(phrase).any(|(start, found)| {
        edge(text[..start].chars().next_back())
            && edge(text[start + found.len()..].chars().next())
            && accept(&text[..start])
    })
}

/// Words that point at something already there: "the plan", "that approach".
const POINTERS: [&str; 16] = [
    "the", "this", "that", "these", "those", "your", "my", "our", "its", "their", "his", "her", "current", "existing",
    "approved", "same",
];

/// False when the text in front of a planning word shows the word names an
/// existing plan rather than asking for a new one.
fn is_request(before: &str) -> bool {
    let previous = before.split(|c: char| !c.is_alphanumeric()).rfind(|word| !word.is_empty());
    !previous.is_some_and(|word| POINTERS.contains(&word))
}

/// A routine request is a short one. Longer messages that happen to contain
/// "what is" or "explain" are real work.
const ROUTINE_WORD_LIMIT: usize = 12;

/// The share of quota above which an agent keeps a conversation it holds.
const COMFORTABLE: f32 = 0.25;

/// What each place down a route costs a choice when quota is compared.
const LEAN: f32 = 0.9;

/// Parts of a model name that do not tell one model from another.
const FILLER: [&str; 6] = ["high", "medium", "xhigh", "gemini", "claude", "codex"];

impl Router {
    /// Drops choices whose agent is not configured. A list left empty falls
    /// back to every agent in tab order, each on its own default model.
    pub fn for_agents(mut self, agents: &[String]) -> Router {
        for route in [&mut self.plan, &mut self.build, &mut self.routine, &mut self.looped] {
            route.retain(|candidate| agents.contains(&candidate.agent));
            if route.is_empty() {
                *route = agents.iter().map(|agent| Candidate { agent: agent.clone(), model: None }).collect();
            }
        }
        self
    }

    pub fn classify(&self, text: &str) -> TaskType {
        let text = text.to_lowercase();
        // "the plan looks good" talks about a plan that exists; it does not
        // ask for one.
        let asks_for_plan =
            self.plan_words.iter().any(|word| has_phrase_where(&text, &word.to_lowercase(), is_request));
        let short = text.split_whitespace().count() <= ROUTINE_WORD_LIMIT;
        let routine = short && self.routine_words.iter().any(|word| has_phrase(&text, &word.to_lowercase()));
        // Planning wins when both kinds of word appear: a wrong "plan" costs
        // one approval key press, a wrong "routine" sends hard work to the
        // smallest model.
        if asks_for_plan {
            TaskType::Plan
        } else if routine {
            TaskType::Routine
        } else {
            TaskType::Build
        }
    }

    pub fn route(&self, task: TaskType) -> &[Candidate] {
        match task {
            TaskType::Plan => &self.plan,
            TaskType::Build => &self.build,
            TaskType::Routine => &self.routine,
            TaskType::Loop => &self.looped,
        }
    }

    /// Picks who runs a task. `unavailable` returns why a choice cannot run
    /// right now, or `None` when it can. `remaining` is the share of quota
    /// it has left, from 0 to 1. Both get the model as well as the agent,
    /// because some subscriptions count each family of models separately.
    pub fn choose(
        &self,
        task: TaskType,
        ask: Ask,
        unavailable: impl Fn(&Candidate) -> Option<String>,
        remaining: impl Fn(&Candidate) -> f32,
    ) -> Option<Decision> {
        let route = self.route(task);
        // What the user names is used even if alb thinks it cannot run:
        // they get to see it fail rather than be silently overruled.
        let on_agent = |agent: &str| {
            route
                .iter()
                .find(|candidate| candidate.agent == agent)
                .cloned()
                .unwrap_or(Candidate { agent: agent.to_string(), model: None })
        };
        if let Some(alias) = ask.model
            && let Some(candidate) = self.resolve_model(alias)
        {
            return Some(Decision { candidate, why: format!("you asked for {alias}") });
        }
        if let Some(agent) = ask.agent {
            return Some(Decision { candidate: on_agent(agent), why: format!("you asked for {agent}") });
        }
        if let Some(agent) = ask.pin {
            return Some(Decision { candidate: on_agent(agent), why: format!("pinned to {agent}") });
        }
        if let Some(agent) = ask.prefer
            && let Some(candidate) = route.iter().find(|c| c.agent == agent && unavailable(c).is_none())
        {
            return Some(Decision { candidate: candidate.clone(), why: "same session, keeps the context".into() });
        }
        if let Some(agent) = ask.stay
            && let Some(candidate) =
                route.iter().find(|c| c.agent == agent && unavailable(c).is_none() && remaining(c) >= COMFORTABLE)
        {
            return Some(Decision { candidate: candidate.clone(), why: "same conversation".into() });
        }

        // Free choice: the work goes where the most quota is left, so every
        // subscription is used and none is drained while another sits
        // idle. The order of the list is a lean, not a wall: each place
        // down needs about a tenth more left to be picked.
        let mut first_skipped = None;
        let mut first_able: Option<(usize, f32)> = None;
        let mut best: Option<(usize, f32)> = None;
        for (index, candidate) in route.iter().enumerate() {
            if let Some(reason) = unavailable(candidate) {
                first_skipped.get_or_insert_with(|| format!("{} {reason}", candidate.agent));
                continue;
            }
            let left = remaining(candidate).clamp(0.0, 1.0);
            first_able.get_or_insert((index, left));
            let score = LEAN.powi(index as i32) * left;
            if best.is_none_or(|(_, top)| score > top) {
                best = Some((index, score));
            }
        }
        let (chosen, _) = best?;
        let (first, first_left) = first_able?;
        let why = if chosen != first {
            let passed_over = if route[first].agent == route[chosen].agent {
                route[first].label()
            } else {
                route[first].agent.clone()
            };
            format!("more quota left than {passed_over} at {:.0}%", first_left * 100.0)
        } else {
            first_skipped.unwrap_or_else(|| format!("first choice for {} work", task.label()))
        };
        Some(Decision { candidate: route[chosen].clone(), why })
    }

    fn all(&self) -> impl Iterator<Item = &Candidate> {
        self.plan.iter().chain(&self.build).chain(&self.routine)
    }

    /// Short names that can follow `@` to force a model: `fable`, `neon`...
    pub fn model_aliases(&self, agents: &[String]) -> Vec<String> {
        let mut aliases: Vec<String> = Vec::new();
        for model in self.all().filter_map(|candidate| candidate.model.as_deref()) {
            for part in model.split('-') {
                let distinctive =
                    part.len() >= 4 && part.chars().all(|c| c.is_ascii_alphabetic()) && !FILLER.contains(&part);
                if distinctive
                    && !agents.iter().any(|agent| agent == part)
                    && !aliases.iter().any(|alias| alias == part)
                {
                    aliases.push(part.to_string());
                }
            }
        }
        aliases
    }

    /// The first choice, in plan, build, routine order, whose model matches
    /// a name given after `@`.
    pub fn resolve_model(&self, alias: &str) -> Option<Candidate> {
        self.all()
            .find(|candidate| {
                candidate
                    .model
                    .as_deref()
                    .is_some_and(|model| model == alias || model.split('-').any(|part| part == alias))
            })
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(text: &str) -> Candidate {
        Candidate::parse(text).unwrap()
    }
    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }
    fn all_fine(_: &Candidate) -> Option<String> {
        None
    }
    fn router() -> Router {
        Router::default()
    }
    fn full(_: &Candidate) -> f32 {
        1.0
    }

    #[test]
    fn a_choice_is_an_agent_with_an_optional_model() {
        assert_eq!(c("claude:sonnet"), Candidate { agent: "claude".into(), model: Some("sonnet".into()) });
        assert_eq!(c("codex"), Candidate { agent: "codex".into(), model: None });
        assert_eq!(
            c(" agy : gemini-4-neon-high "),
            Candidate { agent: "agy".into(), model: Some("gemini-4-neon-high".into()) }
        );
        assert!(Candidate::parse("").is_err());
        assert!(Candidate::parse(":sonnet").is_err());
        assert!(Candidate::parse("claude:").is_err());
    }

    #[test]
    fn a_choice_is_shown_the_way_the_tab_bar_shows_it() {
        assert_eq!(c("claude:sonnet").label(), "claude·sonnet");
        assert_eq!(c("codex").label(), "codex");
    }

    #[test]
    fn default_routes_put_claude_first_then_claude_through_agy() {
        let r = router();
        assert_eq!(
            r.route(TaskType::Plan),
            [c("claude:fable"), c("agy:claude-opus-5-5-high"), c("agy:gemini-4-neon-high"), c("codex")]
        );
        assert_eq!(
            r.route(TaskType::Build),
            [c("claude:sonnet"), c("agy:claude-sonnet-5-5-medium"), c("codex"), c("agy:gemini-4-neon-medium")]
        );
        // agy has no Haiku, so its small Gemini model is the second choice
        assert_eq!(r.route(TaskType::Routine), [c("claude:haiku"), c("agy:gemini-4-hydrogen-low"), c("codex")]);
    }

    #[test]
    fn background_loops_have_their_own_route_and_no_wording_selects_it() {
        let r = router();
        assert_eq!(r.route(TaskType::Loop), [c("claude:sonnet"), c("codex"), c("agy:gemini-4-neon-medium")]);
        assert_eq!(TaskType::Loop.label(), "loop");
        assert_ne!(r.classify("loop over the files and fix them"), TaskType::Loop);
        assert_eq!(router().for_agents(&names(&["codex"])).route(TaskType::Loop), [c("codex")]);
    }

    #[test]
    fn wording_decides_the_kind_of_task() {
        let r = router();
        for text in [
            "redesign the auth system to support SSO",
            "Plan the migration to Postgres",
            "what approach should we take for caching?",
            "write a spec for the export feature",
        ] {
            assert_eq!(r.classify(text), TaskType::Plan, "{text}");
        }
        for text in [
            "fix the typo in the README",
            "rename getUser to fetchUser",
            "run the tests",
            "what does this function do?",
            "bump the version to 1.2.0",
        ] {
            assert_eq!(r.classify(text), TaskType::Routine, "{text}");
        }
        for text in
            ["add rate limiting to the /login endpoint", "fix the crash when the list is empty", "implement dark mode"]
        {
            assert_eq!(r.classify(text), TaskType::Build, "{text}");
        }
    }

    #[test]
    fn keywords_match_whole_words_only() {
        let r = router();
        assert_eq!(r.classify("add a floorplan viewer"), TaskType::Build);
        assert_eq!(r.classify("add formatted dates to the report"), TaskType::Build);
        assert_eq!(r.classify("PLAN: the new billing flow"), TaskType::Plan);
    }

    #[test]
    fn the_first_choice_wins_when_everything_can_run() {
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, full).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
        assert_eq!(d.why, "first choice for build work");
    }

    #[test]
    fn an_agent_that_cannot_run_is_skipped_and_the_reason_is_given() {
        let no_claude = |c: &Candidate| (c.agent == "claude").then(|| "is not installed".to_string());
        let d = router().choose(TaskType::Build, Ask::default(), no_claude, full).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        assert_eq!(d.why, "claude is not installed");

        let only_codex = |c: &Candidate| (c.agent != "codex").then(|| "is not installed".to_string());
        assert_eq!(router().choose(TaskType::Plan, Ask::default(), only_codex, full).unwrap().candidate, c("codex"));
        let nothing = |_: &Candidate| Some("is not installed".to_string());
        assert_eq!(router().choose(TaskType::Plan, Ask::default(), nothing, full), None);
    }

    #[test]
    fn work_goes_to_the_subscription_with_the_most_quota_left() {
        // balancing, not failover: claude is first in the list, but half
        // of it is spent while the others have not been touched
        let half = |c: &Candidate| if c.agent == "claude" { 0.5 } else { 1.0 };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, half).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        assert_eq!(d.why, "more quota left than claude at 50%");
    }

    #[test]
    fn the_figures_of_the_first_real_week_send_work_away_from_claude() {
        // 2026-12-03: claude 34% used, agy's claude models 26% used, codex
        // untouched. Every message went to claude.
        let seen = |c: &Candidate| match c.agent.as_str() {
            "claude" => 0.66,
            "agy" => 0.74,
            _ => 1.0,
        };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, seen).unwrap();
        assert_eq!(d.candidate, c("codex"));
        assert_eq!(d.why, "more quota left than claude at 66%");
        // and once codex has done its share, the work moves on
        let later = |c: &Candidate| match c.agent.as_str() {
            "claude" => 0.66,
            "agy" => 0.74,
            _ => 0.70,
        };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, later).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
    }

    #[test]
    fn the_order_of_a_route_decides_when_quota_is_about_even() {
        let close = |c: &Candidate| if c.agent == "claude" { 0.95 } else { 1.0 };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, close).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
        assert_eq!(d.why, "first choice for build work");
    }

    #[test]
    fn an_agent_that_is_nearly_out_gives_way_to_the_next_choice() {
        // spending the last of one subscription while another sits idle is
        // exactly what alb is for
        let nearly_out = |c: &Candidate| if c.agent == "claude" { 0.10 } else { 1.0 };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, nearly_out).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        assert_eq!(d.why, "more quota left than claude at 10%");
    }

    #[test]
    fn two_models_of_one_agent_are_told_apart_in_the_reason() {
        // agy's claude models are nearly spent, its gemini models are not
        let r = router().for_agents(&names(&["agy"]));
        let left = |c: &Candidate| if c.model.as_deref().is_some_and(|m| m.starts_with("claude")) { 0.2 } else { 1.0 };
        let d = r.choose(TaskType::Build, Ask::default(), all_fine, left).unwrap();
        assert_eq!(d.candidate, c("agy:gemini-4-neon-medium"));
        assert_eq!(d.why, "more quota left than agy·claude-sonnet-5-5-medium at 20%");
    }

    #[test]
    fn when_everyone_is_low_the_one_with_the_most_left_for_its_place_wins() {
        let low = |c: &Candidate| match c.agent.as_str() {
            "claude" => 0.05,
            "agy" => 0.02,
            _ => 0.03,
        };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, low).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
    }

    #[test]
    fn low_quota_does_not_overrule_what_the_user_asked_for() {
        let nearly_out = |c: &Candidate| if c.agent == "claude" { 0.01 } else { 1.0 };
        let ask = Ask { agent: Some("claude"), ..Ask::default() };
        assert_eq!(router().choose(TaskType::Build, ask, all_fine, nearly_out).unwrap().candidate, c("claude:sonnet"));
    }

    #[test]
    fn a_limit_on_one_family_of_models_leaves_the_agents_other_models_usable() {
        // agy counts its Gemini models and its Claude models separately
        let out = |c: &Candidate| {
            let gemini_through_agy = c.agent == "agy" && c.model.as_deref().is_some_and(|m| m.starts_with("gemini"));
            (c.agent == "claude" || gemini_through_agy).then(|| "is out".to_string())
        };
        let d = router().choose(TaskType::Build, Ask::default(), out, full).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        let d = router().choose(TaskType::Routine, Ask::default(), out, full).unwrap();
        assert_eq!(d.candidate, c("codex"), "agy's only routine model is a Gemini one");
    }

    #[test]
    fn naming_an_agent_sends_the_task_there_with_the_model_for_that_kind_of_work() {
        let ask = Ask { agent: Some("agy"), ..Ask::default() };
        let d = router().choose(TaskType::Plan, ask, all_fine, full).unwrap();
        assert_eq!(d.candidate, c("agy:claude-opus-5-5-high"));
        assert_eq!(d.why, "you asked for agy");

        let unknown = Ask { agent: Some("shell"), ..Ask::default() };
        assert_eq!(router().choose(TaskType::Plan, unknown, all_fine, full).unwrap().candidate, c("shell"));
    }

    #[test]
    fn a_pin_holds_until_an_at_sign_overrides_it_for_one_task() {
        let pinned = Ask { pin: Some("codex"), ..Ask::default() };
        let d = router().choose(TaskType::Build, pinned, all_fine, full).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("codex"), "pinned to codex"));

        let both = Ask { pin: Some("codex"), agent: Some("claude"), ..Ask::default() };
        assert_eq!(router().choose(TaskType::Build, both, all_fine, full).unwrap().candidate, c("claude:sonnet"));
    }

    #[test]
    fn naming_a_model_picks_the_choice_that_offers_it() {
        let r = router();
        assert_eq!(r.resolve_model("fable"), Some(c("claude:fable")));
        assert_eq!(r.resolve_model("neon"), Some(c("agy:gemini-4-neon-high")));
        assert_eq!(r.resolve_model("sonnet"), Some(c("claude:sonnet")));
        assert_eq!(r.resolve_model("gemini-4-hydrogen-low"), Some(c("agy:gemini-4-hydrogen-low")));
        assert_eq!(r.resolve_model("gpt-9"), None);

        let ask = Ask { model: Some("neon"), pin: Some("codex"), ..Ask::default() };
        let d = r.choose(TaskType::Routine, ask, all_fine, full).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("agy:gemini-4-neon-high"), "you asked for neon"));
    }

    #[test]
    fn model_names_usable_after_an_at_sign_leave_out_agents_and_filler() {
        let aliases = router().model_aliases(&names(&["claude", "codex", "agy"]));
        for expected in ["fable", "sonnet", "haiku", "opus", "neon", "hydrogen"] {
            assert!(aliases.contains(&expected.to_string()), "{expected} missing from {aliases:?}");
        }
        for unwanted in ["claude", "gemini", "high", "medium", "low", "4", "5"] {
            assert!(!aliases.contains(&unwanted.to_string()), "{unwanted} should not be in {aliases:?}");
        }
    }

    #[test]
    fn the_agent_that_holds_the_context_is_preferred_when_it_can_do_the_task() {
        let ask = Ask { prefer: Some("agy"), ..Ask::default() };
        let d = router().choose(TaskType::Build, ask, all_fine, full).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        assert_eq!(d.why, "same session, keeps the context");

        let agy_down = |c: &Candidate| (c.agent == "agy").then(|| "has exited".to_string());
        assert_eq!(router().choose(TaskType::Build, ask, agy_down, full).unwrap().candidate, c("claude:sonnet"));
    }

    #[test]
    fn a_plan_that_already_exists_is_not_a_request_for_one() {
        // every message is classified now, so talk about "the plan" must
        // not start the planning flow again
        let r = router();
        for text in [
            "the plan looks good, go ahead and build it",
            "the design looks off, make the button bigger",
            "go with that approach",
            "stick to our strategy and fix the tests",
            "what's the plan?",
        ] {
            assert_ne!(r.classify(text), TaskType::Plan, "{text}");
        }
        for text in
            ["design a login page", "how should we structure the cache?", "give me options for the storage layer"]
        {
            assert_eq!(r.classify(text), TaskType::Plan, "{text}");
        }
    }

    #[test]
    fn only_a_short_message_counts_as_routine() {
        // "what is" appears, but this is real work for a capable model
        let asked =
            "take a look at my product analytics, what is something exciting? How can i make it even more exciting?";
        assert_eq!(router().classify(asked), TaskType::Build);
        assert_eq!(router().classify("what is a monad?"), TaskType::Routine);
    }

    #[test]
    fn a_conversation_stays_with_its_agent_while_that_agent_has_plenty_left() {
        let ask = Ask { stay: Some("codex"), ..Ask::default() };
        let d = router().choose(TaskType::Build, ask, all_fine, full).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("codex"), "same conversation"));

        // the model still follows the kind of work
        let ask = Ask { stay: Some("claude"), ..Ask::default() };
        assert_eq!(router().choose(TaskType::Routine, ask, all_fine, full).unwrap().candidate, c("claude:haiku"));
        assert_eq!(router().choose(TaskType::Plan, ask, all_fine, full).unwrap().candidate, c("claude:fable"));
    }

    #[test]
    fn a_conversation_moves_on_when_its_agent_runs_low_or_cannot_run() {
        let ask = Ask { stay: Some("codex"), ..Ask::default() };
        let codex_low = |c: &Candidate| if c.agent == "codex" { 0.10 } else { 1.0 };
        let d = router().choose(TaskType::Build, ask, all_fine, codex_low).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));

        let codex_out = |c: &Candidate| (c.agent == "codex").then(|| "hit its limit".to_string());
        assert_eq!(router().choose(TaskType::Build, ask, codex_out, full).unwrap().candidate, c("claude:sonnet"));
    }

    #[test]
    fn what_the_user_names_beats_staying_in_the_conversation() {
        let ask = Ask { stay: Some("codex"), agent: Some("agy"), ..Ask::default() };
        assert_eq!(router().choose(TaskType::Build, ask, all_fine, full).unwrap().candidate.agent, "agy");
        let ask = Ask { stay: Some("codex"), pin: Some("claude"), ..Ask::default() };
        assert_eq!(router().choose(TaskType::Build, ask, all_fine, full).unwrap().candidate.agent, "claude");
    }

    #[test]
    fn routes_follow_the_agents_that_are_configured() {
        let r = router().for_agents(&names(&["claude", "codex"]));
        assert_eq!(r.route(TaskType::Build), [c("claude:sonnet"), c("codex")]);

        // none of the default agents: every agent, in tab order, default model
        let r = router().for_agents(&names(&["one", "two"]));
        assert_eq!(r.route(TaskType::Plan), [c("one"), c("two")]);
        assert_eq!(r.route(TaskType::Routine), [c("one"), c("two")]);
    }
}
