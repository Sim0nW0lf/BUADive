//! Session-local user instructions survive short-lived provider threads. These
//! records are references only, never an executable queue or a source of UI IDs.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// A reply can be a whole overview the user refers to later, so it is kept in full length.
const KEPT_REPLY: usize = 2048;
/// A request that starts this soon after the last one is often its second half.
const SAME_BREATH: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Default)]
pub(crate) struct Recall {
    entries: VecDeque<Entry>,
}

#[derive(Debug, Clone)]
struct Entry {
    goal: String,
    result: Option<String>,
    /// The request is not settled. The reply, if any, was a question or an error.
    open: bool,
    at: Instant,
}

fn clip(s: &str, limit: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= limit {
        return s.into();
    }
    let tail = s.char_indices().rev().nth(limit / 3 - 1).unwrap().0;
    format!(
        "{} … {}",
        s.chars().take(limit * 2 / 3 - 3).collect::<String>(),
        &s[tail..]
    )
}

impl Recall {
    pub fn discard(&mut self, goal: &str) {
        let goal = clip(goal, 2048);
        self.entries.retain(|e| e.goal != goal);
    }

    pub fn remember(&mut self, goal: &str, result: Option<&str>) {
        self.store(goal, result, result.is_none());
    }

    /// Keeps what was asked back, so a short answer from the user makes sense later.
    pub fn remember_open(&mut self, goal: &str, reply: &str) {
        self.store(goal, Some(reply), true);
    }

    fn store(&mut self, goal: &str, result: Option<&str>, open: bool) {
        let goal = clip(goal, 2048);
        if goal.is_empty() || crate::agenda::is_destructive_goal(&goal) {
            return;
        }
        self.entries.retain(|e| e.goal != goal);
        self.entries.push_back(Entry {
            goal,
            result: result.map(|s| clip(s, KEPT_REPLY)),
            open,
            at: Instant::now(),
        });
        if self.entries.len() > 64 {
            self.entries.pop_front();
        }
    }

    pub fn render(&self, active: &str, rebuild: bool) -> String {
        let query = active.to_lowercase();
        let words: Vec<_> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| {
                w.len() >= 4
                    && !buadive_core::german::is_common(w)
                    && !matches!(
                        *w,
                        "this"
                            | "that"
                            | "please"
                            | "what"
                            | "have"
                            | "with"
                            | "just"
                            | "from"
                            | "your"
                            | "then"
                    )
            })
            .take(32)
            .collect();
        let follow_up = [
            "continue",
            "i told",
            "before",
            "earlier",
            "original",
            "forget",
            "last task",
            "previous",
            "again",
        ]
        .iter()
        .any(|p| query.contains(p))
            || buadive_core::german::refers_back(&query);
        let mut ranked = Vec::new();
        for (age, e) in self.entries.iter().rev().enumerate() {
            if e.goal == active {
                continue;
            }
            let said = format!("{} {}", e.goal, e.result.as_deref().unwrap_or_default()).to_lowercase();
            let hits = words.iter().filter(|w| said.contains(**w)).count();
            let unfinished = e.open;
            if age < 6 || hits > 0 || (unfinished && (follow_up || rebuild || age < 6)) {
                let score = hits.min(5) * 3
                    + usize::from(age < 4) * 6
                    + usize::from(unfinished && follow_up) * 10;
                ranked.push((score, age, hits, e));
            }
        }
        ranked.sort_by_key(|(score, age, ..)| (std::cmp::Reverse(*score), *age));
        let mut budget: usize = if follow_up || rebuild { 12_000 } else { 4_000 };
        let mut lines = Vec::new();
        for (_, age, hits, e) in ranked.into_iter().take(14) {
            if budget < 160 {
                break;
            }
            // The latest replies and those about the same thing stay long. The rest only gives the thread.
            let room = if age < 3 || hits > 0 { 1200 } else { 300 };
            let result = match &e.result {
                Some(reply) if e.open => format!("not settled, you replied: {}", clip(reply, room)),
                Some(reply) => clip(reply, room),
                None => "interrupted or unresolved".into(),
            };
            let line = format!(
                "- {:?} -> {:?}\n",
                clip(
                    &e.goal,
                    budget
                        .saturating_sub(32 + result.chars().count())
                        .clamp(48, 2048)
                ),
                result
            );
            let size = line.chars().count();
            if size > budget {
                continue;
            }
            budget -= size;
            lines.push((age, line));
        }
        if lines.is_empty() {
            return String::new();
        }
        lines.sort_by_key(|(age, _)| std::cmp::Reverse(*age));
        let mut out = String::from(
            "[SAME SESSION, oldest first] Reference only. Resolve follow-ups against the last substantive request. Prior replies are unverified. Never replay, submit or resume from history alone. Follow the current goal and check live targets.\n",
        );
        for (_, line) in lines {
            out.push_str(&line);
        }
        if let Some(last) = self.entries.back().filter(|e| e.goal != active && e.at.elapsed() < SAME_BREATH) {
            out.push_str(&format!(
                "The last request ended {} seconds ago. If the new words continue, correct or answer it, read both as one request and never ask for what was already said.\n",
                last.at.elapsed().as_secs()
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_request_survives_detours_and_thread_rotation() {
        let mut r = Recall::default();
        r.remember(
            "Review the logs and draft a report. Do not press Enter.",
            None,
        );
        for n in 0..20 {
            r.remember(&format!("Switch tab {n}"), Some("Switched"));
        }
        let prompt = r.render("Do what I told you before", true);
        assert!(prompt.contains("Review the logs"));
        assert!(prompt.contains("Do not press Enter"));
        assert!(
            r.render("find the report", false)
                .contains("Review the logs")
        );
        r.remember(
            "Review the logs and draft a report. Do not press Enter.",
            Some("Drafted"),
        );
        assert!(
            !r.render("continue", true)
                .contains("interrupted or unresolved")
        );
        assert!(Recall::default().render("continue", true).is_empty());
    }

    #[test]
    fn cancelled_instructions_are_not_candidates_for_continue() {
        let mut r = Recall::default();
        r.remember("Review the build", None);
        r.remember("Check the old report", None);
        r.discard("Check the old report");
        r.remember("Delete the original file", None);
        let prompt = r.render("continue", true);
        assert!(prompt.contains("Review the build"));
        assert!(!prompt.contains("old report") && !prompt.contains("Delete"));
    }

    #[test]
    fn bounded_unicode_history_keeps_final_constraint() {
        let mut r = Recall::default();
        for i in 0..75 {
            r.remember(&format!("{} {i} draft only", "é".repeat(3000)), None);
        }
        assert_eq!(r.entries.len(), 64);
        let prompt = r.render("continue", true);
        assert!(prompt.contains("74 draft only"));
        assert!(r.render("draft", false).contains("74 draft only"));
        assert!(prompt.chars().count() < 12_800);
    }

    #[test]
    fn a_short_german_remark_finds_the_overview_it_refers_to() {
        let mut r = Recall::default();
        r.remember(
            "Gab es nicht auch eine Nachricht von Anna?",
            Some(&format!("{} Anna möchte deine Meinung zum neuen Entwurf. {}", "Termine. ".repeat(20), "Rechnungen. ".repeat(20))),
        );
        for n in 0..20 {
            r.remember(&format!("Schritt {n}"), Some("Erledigt."));
        }
        r.remember_open("Man muss die Farben noch anpassen.", "Welche Farben meinst du?");
        let prompt = r.render("Meine Meinung zu dem Entwurf ist, dass man das umsetzen kann.", true);
        assert!(prompt.contains("Anna möchte deine Meinung zum neuen Entwurf"));
        assert!(prompt.contains("not settled, you replied: Welche Farben meinst du?"));
        assert!(prompt.contains("read both as one request"));
    }
}
