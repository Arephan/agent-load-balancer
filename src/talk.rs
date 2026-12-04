//! Whether the conversation with an agent is still going.
//!
//! A follow-up belongs with the agent that holds the conversation. After a
//! long silence the next message is a new task, and alb is free to give it
//! to whichever agent has the most quota left.

use std::time::{Duration, Instant};

/// Output closer together than this is one run of drawing.
const RUN_GAP: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, Default)]
pub struct Talk {
    /// When the conversation last moved: something was said to the agent,
    /// or the agent was at work.
    moved_at: Option<Instant>,
    /// When the run of drawing that is going on began.
    drawing_since: Option<Instant>,
    last_drawn: Option<Instant>,
}

impl Talk {
    /// Something was typed into the agent.
    pub fn said(&mut self, now: Instant) {
        self.moved_at = Some(now);
    }

    /// The agent drew on its screen. An agent at work draws for seconds on
    /// end: a spinner, a reply coming in. A single burst is a redraw, after
    /// the window was resized or got the focus back, and says nothing.
    pub fn drew(&mut self, now: Instant, working_for: Duration) {
        let since = match (self.drawing_since, self.last_drawn) {
            (Some(since), Some(last)) if now.saturating_duration_since(last) < RUN_GAP => since,
            _ => now,
        };
        self.drawing_since = Some(since);
        self.last_drawn = Some(now);
        // Before anything is said there is no conversation to keep going:
        // a program that is starting draws for a while too.
        if self.moved_at.is_some() && now.saturating_duration_since(since) >= working_for {
            self.moved_at = Some(now);
        }
    }

    /// True while the last thing said or done is less than `idle` ago.
    pub fn live(&self, now: Instant, idle: Duration) -> bool {
        self.moved_at.is_some_and(|at| now.saturating_duration_since(at) < idle)
    }

    /// True while the agent is at work on something that was said to it:
    /// it has drawn without a break for `working_for`, and the last of it
    /// is no longer ago than the gap between two frames.
    pub fn working(&self, now: Instant, working_for: Duration) -> bool {
        self.working_until(working_for).is_some_and(|until| now < until)
    }

    /// When a run of work that is going on counts as over, unless the
    /// agent draws again before then.
    pub fn working_until(&self, working_for: Duration) -> Option<Instant> {
        let (since, last) = (self.drawing_since?, self.last_drawn?);
        (self.moved_at.is_some() && last.saturating_duration_since(since) >= working_for).then(|| last + RUN_GAP)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: Duration = Duration::from_secs(900);
    const WORKING: Duration = Duration::from_secs(2);

    fn minutes(n: u64) -> Duration {
        Duration::from_secs(n * 60)
    }

    #[test]
    fn nothing_said_is_no_conversation() {
        let start = Instant::now();
        let mut talk = Talk::default();
        assert!(!talk.live(start, IDLE));
        // a program that is starting draws for a while; nobody has spoken
        for tenth in 0..50 {
            talk.drew(start + Duration::from_millis(tenth * 100), WORKING);
        }
        assert!(!talk.live(start + Duration::from_secs(5), IDLE));
    }

    #[test]
    fn a_conversation_goes_quiet_some_time_after_the_last_word() {
        let start = Instant::now();
        let mut talk = Talk::default();
        talk.said(start);
        assert!(talk.live(start + minutes(14), IDLE));
        assert!(!talk.live(start + minutes(15), IDLE));
        talk.said(start + minutes(20));
        assert!(talk.live(start + minutes(21), IDLE));
    }

    #[test]
    fn an_agent_at_work_keeps_the_conversation_going() {
        // a task that takes forty minutes: the spinner draws all the while
        let start = Instant::now();
        let mut talk = Talk::default();
        talk.said(start);
        let mut at = start;
        while at < start + minutes(40) {
            at += Duration::from_millis(200);
            talk.drew(at, WORKING);
        }
        assert!(talk.live(start + minutes(42), IDLE), "the answer came two minutes ago");
        assert!(!talk.live(start + minutes(56), IDLE));
    }

    #[test]
    fn an_agent_counts_as_working_while_it_draws_and_a_moment_after() {
        let start = Instant::now();
        let mut talk = Talk::default();
        talk.said(start);
        assert!(!talk.working(start, WORKING), "nothing drawn yet");
        let mut at = start;
        while at < start + Duration::from_secs(5) {
            at += Duration::from_millis(200);
            talk.drew(at, WORKING);
        }
        assert!(talk.working(at + Duration::from_millis(500), WORKING));
        assert_eq!(talk.working_until(WORKING), Some(at + RUN_GAP));
        assert!(!talk.working(at + RUN_GAP, WORKING), "silent for a whole gap: the work is over");
    }

    #[test]
    fn starting_up_and_redrawing_are_not_working() {
        let start = Instant::now();
        // a program that is starting draws for seconds; nobody has spoken
        let mut starting = Talk::default();
        for tenth in 0..50 {
            starting.drew(start + Duration::from_millis(tenth * 100), WORKING);
        }
        assert!(!starting.working(start + Duration::from_secs(5), WORKING));
        assert_eq!(starting.working_until(WORKING), None);

        // one burst after a resize
        let mut resized = Talk::default();
        resized.said(start);
        for ms in [0, 5, 30] {
            resized.drew(start + Duration::from_millis(ms), WORKING);
        }
        assert!(!resized.working(start + Duration::from_millis(40), WORKING));
    }

    #[test]
    fn a_redraw_is_not_work() {
        // the window got the focus back, or was resized: one burst of
        // drawing, which says nothing about the conversation
        let start = Instant::now();
        let mut talk = Talk::default();
        talk.said(start);
        for burst in [minutes(10), minutes(14), minutes(20)] {
            for ms in [0, 5, 30] {
                talk.drew(start + burst + Duration::from_millis(ms), WORKING);
            }
        }
        assert!(!talk.live(start + minutes(20) + Duration::from_secs(1), IDLE));
    }
}
