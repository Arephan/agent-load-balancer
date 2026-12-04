//! Decides which agent and model get a message.
//!
//! The kind of task is read from its wording, and each kind has an ordered
//! list of choices. A message that belongs to a conversation stays with the
//! agent that holds it. A new task goes to the subscription whose quota has
//! the most to spare for the time left before it resets.

use anyhow::{Result, bail};

use crate::quota::Pace;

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
    /// The conversation on screen, while it is going on. A message stays
    /// with its agent for as long as that agent can run at all: how much
    /// quota it has left is no reason to break off a conversation.
    pub stay: Option<Stay<'a>>,
    /// The agent the last conversation was with, once that has gone quiet.
    /// It keeps the next task unless another choice is clearly better off.
    pub last: Option<&'a str>,
}

/// A conversation that is going on.
#[derive(Clone, Copy, Debug)]
pub struct Stay<'a> {
    pub agent: &'a str,
    /// The model it runs on, when alb chose one.
    pub model: Option<&'a str>,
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

/// What each place down a route costs a choice when quota is compared: it
/// needs this much more to spare to be picked.
const LEAN: f32 = 0.05;

/// What the agent of the last conversation is ahead by. Moving the work
/// costs the thread of that conversation, so another choice has to be
/// clearly better off.
const KEEP: f32 = 0.25;

/// Below this an agent's quota is being used up faster than its window
/// allows, and that is the reason given for passing it over.
const BEHIND: f32 = -0.10;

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
    /// right now, or `None` when it can. `pace` says how its quota stands
    /// against the clock. Both get the model as well as the agent, because
    /// some subscriptions count each family of models separately.
    pub fn choose(
        &self,
        task: TaskType,
        ask: Ask,
        unavailable: impl Fn(&Candidate) -> Option<String>,
        pace: impl Fn(&Candidate) -> Pace,
    ) -> Option<Decision> {
        let route = self.route(task);
        // An agent the user names is used even if alb thinks it cannot run:
        // they get to see it fail rather than be silently overruled. Which
        // of its models is alb's to choose, so one that can run comes first.
        let on_agent = |agent: &str| {
            let able = |list: &[Candidate]| list.iter().find(|c| c.agent == agent && unavailable(c).is_none()).cloned();
            able(route)
                .or_else(|| [&self.build, &self.plan, &self.routine].into_iter().find_map(|list| able(list)))
                .or_else(|| route.iter().find(|candidate| candidate.agent == agent).cloned())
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
        if let Some(stay) = ask.stay {
            let for_task = || route.iter().find(|c| c.agent == stay.agent && unavailable(c).is_none()).cloned();
            // A quick question rides on the model the conversation is on:
            // changing it means a restart, and another for the next message.
            let as_it_is = Candidate { agent: stay.agent.to_string(), model: stay.model.map(str::to_string) };
            let kept = match task {
                TaskType::Routine => Some(as_it_is).filter(|c| unavailable(c).is_none()).or_else(for_task),
                _ => for_task(),
            };
            if let Some(candidate) = kept {
                return Some(Decision { candidate, why: "same conversation".into() });
            }
        }

        // Free choice: the work goes where the quota has the most to spare,
        // so every subscription is used and none is drained while another
        // sits idle. The order of the list is a lean, not a wall.
        let mut skipped: Vec<(usize, String)> = Vec::new();
        let mut first_able = None;
        let mut best: Option<(usize, f32)> = None;
        for (index, candidate) in route.iter().enumerate() {
            if let Some(reason) = unavailable(candidate) {
                skipped.push((index, format!("{} {reason}", candidate.agent)));
                continue;
            }
            first_able.get_or_insert(index);
            let kept = if ask.last == Some(candidate.agent.as_str()) { KEEP } else { 0.0 };
            let score = pace(candidate).spare - LEAN * index as f32 + kept;
            if best.is_none_or(|(_, top)| score > top) {
                best = Some((index, score));
            }
        }
        let (chosen, _) = best?;
        let first = first_able?;
        let picked = &route[chosen];

        // The agent the conversation is or was with, when the message
        // leaves it: say why.
        let holder = ask.stay.map(|stay| stay.agent).or(ask.last);
        let holder_at = |able: bool| {
            route.iter().position(|c| Some(c.agent.as_str()) == holder && unavailable(c).is_none() == able)
        };
        let why = if holder == Some(picked.agent.as_str()) {
            "same conversation".to_string()
        } else if let (None, Some(out)) = (holder_at(true), holder_at(false)) {
            format!("{} {}", route[out].agent, unavailable(&route[out]).unwrap_or_default())
        } else {
            // Who would have had it otherwise: the agent of the
            // conversation, or the top of the list.
            let passed = holder_at(true).unwrap_or(first);
            let name = |candidate: &Candidate| {
                if route[passed].agent == picked.agent { candidate.label() } else { candidate.agent.clone() }
            };
            let (theirs, ours) = (pace(&route[passed]), pace(picked));
            if passed == chosen {
                skipped
                    .into_iter()
                    .find(|(index, _)| *index < chosen)
                    .map_or_else(|| format!("first choice for {} work", task.label()), |(_, reason)| reason)
            } else {
                match (theirs.words, ours.words) {
                    (Some(words), _) if theirs.spare < BEHIND => format!("{} is {words}", name(&route[passed])),
                    (_, Some(words)) => format!("{} is {words}", name(picked)),
                    (Some(words), None) => format!("{} is {words}", name(&route[passed])),
                    (None, None) => format!("more to spare than {}", name(&route[passed])),
                }
            }
        };
        Some(Decision { candidate: picked.clone(), why })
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
    /// Nothing is known about anyone's quota, or all are on pace.
    fn even(_: &Candidate) -> Pace {
        Pace::default()
    }
    fn pace(spare: f32, words: &str) -> Pace {
        Pace { spare, words: Some(words.to_string()) }
    }
    fn gemini_out(c: &Candidate) -> Option<String> {
        c.model
            .as_deref()
            .is_some_and(|m| m.starts_with("gemini"))
            .then(|| "is out of quota for another 3d".to_string())
    }
    fn stay(agent: &'static str, model: Option<&'static str>) -> Ask<'static> {
        Ask { stay: Some(Stay { agent, model }), ..Ask::default() }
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
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, even).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
        assert_eq!(d.why, "first choice for build work");
    }

    #[test]
    fn an_agent_that_cannot_run_is_skipped_and_the_reason_is_given() {
        let no_claude = |c: &Candidate| (c.agent == "claude").then(|| "is not installed".to_string());
        let d = router().choose(TaskType::Build, Ask::default(), no_claude, even).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        assert_eq!(d.why, "claude is not installed");

        let only_codex = |c: &Candidate| (c.agent != "codex").then(|| "is not installed".to_string());
        assert_eq!(router().choose(TaskType::Plan, Ask::default(), only_codex, even).unwrap().candidate, c("codex"));
        let nothing = |_: &Candidate| Some("is not installed".to_string());
        assert_eq!(router().choose(TaskType::Plan, Ask::default(), nothing, even), None);
    }

    #[test]
    fn a_choice_further_down_that_cannot_run_is_not_the_reason_for_the_first() {
        // seen 2026-12-04: "build → claude·sonnet (agy is out of quota for
        // another 3d)", though claude was the first choice anyway
        let d = router().choose(TaskType::Build, Ask::default(), gemini_out, even).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
        assert_eq!(d.why, "first choice for build work");
    }

    #[test]
    fn work_goes_where_the_quota_has_the_most_to_spare() {
        // balancing, not failover: claude is first in the list, but it is
        // being used up faster than its week allows and the others are not
        let hot = |c: &Candidate| if c.agent == "claude" { pace(-0.3, "60% used with 6d to go") } else { even(c) };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, hot).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        assert_eq!(d.why, "claude is 60% used with 6d to go");
    }

    #[test]
    fn quota_that_is_about_to_be_lost_is_used_first() {
        // claude is on pace; most of codex's week goes to waste tomorrow
        let expiring = |c: &Candidate| if c.agent == "codex" { pace(0.65, "20% used with 1d to go") } else { even(c) };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, expiring).unwrap();
        assert_eq!(d.candidate, c("codex"));
        assert_eq!(d.why, "codex is 20% used with 1d to go");
    }

    #[test]
    fn the_figures_of_the_first_real_week_send_work_away_from_claude() {
        // 2026-12-03, one day into the week: claude 34% used, agy's claude
        // models 26% used, codex untouched. Every message went to claude.
        let seen = |c: &Candidate| match c.agent.as_str() {
            "claude" => pace(0.66 - 6.0 / 7.0, "34% used with 6d to go"),
            "agy" => pace(0.74 - 6.0 / 7.0, "26% used with 6d to go"),
            _ => even(c),
        };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, seen).unwrap();
        assert_eq!(d.candidate, c("codex"));
        assert_eq!(d.why, "claude is 34% used with 6d to go");
    }

    #[test]
    fn a_week_nearly_used_up_on_its_last_day_is_not_a_reason_to_leave() {
        // 87% used reads as nearly out, but with a day to go it is on
        // pace, and what is left would be lost at the reset. The others
        // have most of their week still to cover.
        let last_day = |c: &Candidate| match c.agent.as_str() {
            "claude" => pace(-0.01, "87% used with 22h to go"),
            "codex" => pace(-0.27, "44% used with 5d 19h to go"),
            _ => pace(-0.25, "53% used with 5d to go"),
        };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, last_day).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
        assert_eq!(d.why, "first choice for build work");
    }

    #[test]
    fn the_order_of_a_route_decides_when_they_are_about_even() {
        let close =
            |c: &Candidate| if c.agent == "claude" { pace(-0.03, "8% used with 6d 10h to go") } else { even(c) };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, close).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
        assert_eq!(d.why, "first choice for build work");
    }

    #[test]
    fn two_models_of_one_agent_are_told_apart_in_the_reason() {
        // agy's claude models are nearly spent, its gemini models are not
        let r = router().for_agents(&names(&["agy"]));
        let spent = |c: &Candidate| {
            if c.model.as_deref().is_some_and(|m| m.starts_with("claude")) {
                pace(-0.6, "80% used with 5d 14h to go")
            } else {
                even(c)
            }
        };
        let d = r.choose(TaskType::Build, Ask::default(), all_fine, spent).unwrap();
        assert_eq!(d.candidate, c("agy:gemini-4-neon-medium"));
        assert_eq!(d.why, "agy·claude-sonnet-5-5-medium is 80% used with 5d 14h to go");
    }

    #[test]
    fn a_reason_is_given_even_when_no_figures_are_known() {
        let hot = |c: &Candidate| Pace { spare: if c.agent == "claude" { -0.4 } else { 0.0 }, words: None };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, hot).unwrap();
        assert_eq!(d.why, "more to spare than claude");
    }

    #[test]
    fn when_everyone_is_behind_the_one_least_behind_for_its_place_wins() {
        let behind = |c: &Candidate| match c.agent.as_str() {
            "claude" => pace(-0.5, "90% used with 4d to go"),
            "agy" => pace(-0.6, "95% used with 4d to go"),
            _ => pace(-0.55, "93% used with 4d to go"),
        };
        let d = router().choose(TaskType::Build, Ask::default(), all_fine, behind).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
    }

    #[test]
    fn being_behind_does_not_overrule_what_the_user_asked_for() {
        let nearly_out =
            |c: &Candidate| if c.agent == "claude" { pace(-0.9, "99% used with 6d to go") } else { even(c) };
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
        let d = router().choose(TaskType::Build, Ask::default(), out, even).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        let d = router().choose(TaskType::Routine, Ask::default(), out, even).unwrap();
        assert_eq!(d.candidate, c("codex"), "agy's only routine model is a Gemini one");
    }

    #[test]
    fn naming_an_agent_picks_a_model_of_it_that_can_run() {
        // agy's Gemini models are out of quota, its Claude models are not.
        // "@agy explain this" used to start agy on the Gemini model.
        let ask = Ask { agent: Some("agy"), ..Ask::default() };
        let d = router().choose(TaskType::Routine, ask, gemini_out, even).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"), "its only routine model is a Gemini one");
        assert_eq!(d.why, "you asked for agy");
        let pinned = Ask { pin: Some("agy"), ..Ask::default() };
        let d = router().choose(TaskType::Routine, pinned, gemini_out, even).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));

        // nothing of it can run: the user still gets what they named, and
        // sees it fail rather than be silently overruled
        let agy_out = |c: &Candidate| (c.agent == "agy").then(|| "is out".to_string());
        let d = router().choose(TaskType::Routine, ask, agy_out, even).unwrap();
        assert_eq!(d.candidate, c("agy:gemini-4-hydrogen-low"));
    }

    #[test]
    fn naming_an_agent_sends_the_task_there_with_the_model_for_that_kind_of_work() {
        let ask = Ask { agent: Some("agy"), ..Ask::default() };
        let d = router().choose(TaskType::Plan, ask, all_fine, even).unwrap();
        assert_eq!(d.candidate, c("agy:claude-opus-5-5-high"));
        assert_eq!(d.why, "you asked for agy");

        let unknown = Ask { agent: Some("shell"), ..Ask::default() };
        assert_eq!(router().choose(TaskType::Plan, unknown, all_fine, even).unwrap().candidate, c("shell"));
    }

    #[test]
    fn a_pin_holds_until_an_at_sign_overrides_it_for_one_task() {
        let pinned = Ask { pin: Some("codex"), ..Ask::default() };
        let d = router().choose(TaskType::Build, pinned, all_fine, even).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("codex"), "pinned to codex"));

        let both = Ask { pin: Some("codex"), agent: Some("claude"), ..Ask::default() };
        assert_eq!(router().choose(TaskType::Build, both, all_fine, even).unwrap().candidate, c("claude:sonnet"));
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
        let d = r.choose(TaskType::Routine, ask, all_fine, even).unwrap();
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
        let d = router().choose(TaskType::Build, ask, all_fine, even).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        assert_eq!(d.why, "same session, keeps the context");

        let agy_down = |c: &Candidate| (c.agent == "agy").then(|| "has exited".to_string());
        assert_eq!(router().choose(TaskType::Build, ask, agy_down, even).unwrap().candidate, c("claude:sonnet"));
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
    fn a_conversation_stays_with_its_agent_however_little_that_agent_has_left() {
        // seen 2026-12-04: above 75% used, every message left the agent the
        // conversation was with, even right after the user sent it back
        let nearly_out =
            |c: &Candidate| if c.agent == "codex" { pace(-0.9, "97% used with 6d to go") } else { even(c) };
        let d = router().choose(TaskType::Build, stay("codex", None), all_fine, nearly_out).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("codex"), "same conversation"));
    }

    #[test]
    fn real_work_in_a_conversation_gets_the_model_for_it() {
        let ask = stay("claude", Some("haiku"));
        assert_eq!(router().choose(TaskType::Build, ask, all_fine, even).unwrap().candidate, c("claude:sonnet"));
        assert_eq!(router().choose(TaskType::Plan, ask, all_fine, even).unwrap().candidate, c("claude:fable"));
    }

    #[test]
    fn a_quick_question_rides_on_the_model_the_conversation_is_on() {
        // a restart onto the small model for one question, and back again
        // for the next message, costs more than it saves
        let d = router().choose(TaskType::Routine, stay("claude", Some("sonnet")), all_fine, even).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("claude:sonnet"), "same conversation"));
        // a model alb did not choose is left alone as well
        let d = router().choose(TaskType::Routine, stay("claude", None), all_fine, even).unwrap();
        assert_eq!(d.candidate, c("claude"));
    }

    #[test]
    fn a_conversation_moves_on_only_when_its_agent_cannot_run() {
        let codex_out = |c: &Candidate| (c.agent == "codex").then(|| "hit its limit".to_string());
        let d = router().choose(TaskType::Build, stay("codex", None), codex_out, even).unwrap();
        assert_eq!(d.candidate, c("claude:sonnet"));
        assert_eq!(d.why, "codex hit its limit");
        // a quick question too
        let d = router().choose(TaskType::Routine, stay("codex", None), codex_out, even).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("claude:haiku"), "codex hit its limit"));
    }

    #[test]
    fn after_a_pause_the_work_stays_where_it_was_unless_another_is_clearly_better_off() {
        let ask = Ask { last: Some("claude"), ..Ask::default() };
        // a little behind: not worth losing the thread for
        let a_little =
            |c: &Candidate| if c.agent == "claude" { pace(-0.15, "40% used with 5d to go") } else { even(c) };
        let d = router().choose(TaskType::Build, ask, all_fine, a_little).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("claude:sonnet"), "same conversation"));
        // far behind: the next task goes elsewhere, and says why
        let far = |c: &Candidate| if c.agent == "claude" { pace(-0.58, "87% used with 5d to go") } else { even(c) };
        let d = router().choose(TaskType::Build, ask, all_fine, far).unwrap();
        assert_eq!(d.candidate, c("agy:claude-sonnet-5-5-medium"));
        assert_eq!(d.why, "claude is 87% used with 5d to go");
    }

    #[test]
    fn after_a_pause_the_agent_on_screen_is_preferred_to_the_first_in_the_list() {
        // the talk was with codex. claude is first for build work, but no
        // better off, so there is nothing to gain by moving
        let ask = Ask { last: Some("codex"), ..Ask::default() };
        let d = router().choose(TaskType::Build, ask, all_fine, even).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("codex"), "same conversation"));
    }

    #[test]
    fn after_a_pause_an_agent_that_cannot_run_gives_the_work_up() {
        let ask = Ask { last: Some("codex"), ..Ask::default() };
        let codex_out = |c: &Candidate| (c.agent == "codex").then(|| "is out of quota for another 2h".to_string());
        let d = router().choose(TaskType::Build, ask, codex_out, even).unwrap();
        assert_eq!((d.candidate, d.why.as_str()), (c("claude:sonnet"), "codex is out of quota for another 2h"));
    }

    #[test]
    fn what_the_user_names_beats_staying_in_the_conversation() {
        let ask = Ask { agent: Some("agy"), ..stay("codex", None) };
        assert_eq!(router().choose(TaskType::Build, ask, all_fine, even).unwrap().candidate.agent, "agy");
        let ask = Ask { pin: Some("claude"), ..stay("codex", None) };
        assert_eq!(router().choose(TaskType::Build, ask, all_fine, even).unwrap().candidate.agent, "claude");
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
