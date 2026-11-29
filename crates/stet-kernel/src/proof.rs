//! A Lean proof, step by step, for a cell marked `.steps`.
//!
//! Lean records the goals before every tactic in its info trees, and the
//! REPL hands them over (`allTactics`), each with the proof state it ran
//! in. Running a tactic again on its state gives the goals after it. Put
//! together, each step reads: the tactic, the goals it was given, and what
//! it changed, the way the infoview shows them one cursor position at a
//! time, but all at once.
//!
//! The output is a bundle of [`PROOF`], one entry per proof in the cell:
//! ```json
//! {"proofs": [{"name": "add_zero", "line": 1, "complete": true, "steps": [
//!   {"tactic": "rw [ih]", "line": 6, "column": 5, "depth": 1,
//!    "before": ["k : Nat\nih : …\n⊢ …"], "after": [], "error": null}]}]}
//! ```
//! `after` is `null` when the step could not be replayed (`error` says
//! why). `depth` counts the steps it is nested in: the arms of an
//! `induction … with` sit under it. A plain-text form goes alongside.

use crate::output::Bundle;
use serde_json::{Value, json};

/// The MIME type of a proof shown step by step.
pub const PROOF: &str = "application/vnd.stet.lean-proof+json";

/// One step, as read from the REPL.
#[derive(Clone, Debug, PartialEq)]
struct Step {
    tactic: String,
    start: (u64, u64),
    end: (u64, u64),
    before: Vec<String>,
    after: Option<Vec<String>>,
    status: Option<String>,
    error: Option<String>,
}

/// The bundle for a cell's proofs: `tactics` as the REPL listed them, and
/// for each, the REPL's answer to running it again on its proof state.
/// `None` when the cell has no tactics.
pub(crate) fn bundle(code: &str, tactics: &[Value], replays: &[Option<Value>]) -> Option<Bundle> {
    let steps: Vec<Step> = tactics
        .iter()
        .zip(replays.iter().chain(std::iter::repeat(&None)))
        .filter_map(|(tactic, replay)| step(tactic, replay.as_ref()))
        .collect();
    if steps.is_empty() {
        return None;
    }
    let lines: Vec<&str> = code.lines().collect();
    // Steps by the declaration they are in, in order.
    let mut proofs: Vec<(Option<usize>, Vec<Step>)> = Vec::new();
    for step in steps {
        let owner = owner(&lines, step.start.0 as usize);
        match proofs.last_mut() {
            Some((last, group)) if *last == owner => group.push(step),
            _ => proofs.push((owner, vec![step])),
        }
    }
    let proofs: Vec<Value> = proofs
        .iter()
        .map(|(owner, steps)| proof(&lines, *owner, steps))
        .collect();
    let value = json!({ "proofs": proofs });
    let mut bundle = Bundle::new();
    bundle.insert("text/plain".to_string(), Value::String(plain(&value)));
    bundle.insert(PROOF.to_string(), value);
    Some(bundle)
}

fn step(tactic: &Value, replay: Option<&Value>) -> Option<Step> {
    let at = |key: &str| {
        let pos = tactic.get(key)?;
        Some((pos.get("line")?.as_u64()?, pos.get("column")?.as_u64()?))
    };
    let goals = tactic.get("goals").and_then(Value::as_str).unwrap_or_default();
    let (after, status, error) = match replay {
        Some(replay) if replay.get("message").is_some() => (
            None,
            None,
            replay.get("message").and_then(Value::as_str).map(str::to_string),
        ),
        Some(replay) => (
            replay
                .get("goals")
                .and_then(Value::as_array)
                .map(|goals| goals.iter().filter_map(Value::as_str).map(str::to_string).collect()),
            replay.get("proofStatus").and_then(Value::as_str).map(str::to_string),
            None,
        ),
        None => (None, None, None),
    };
    Some(Step {
        tactic: tactic.get("tactic")?.as_str()?.to_string(),
        start: at("pos")?,
        end: at("endPos").or(at("pos"))?,
        before: split_goals(goals),
        after,
        status,
        error,
    })
}

/// The goals in the REPL's one string for them: blank lines part them.
fn split_goals(goals: &str) -> Vec<String> {
    goals
        .split("\n\n")
        .map(str::trim_end)
        .filter(|goal| !goal.is_empty())
        .map(str::to_string)
        .collect()
}

/// The words that begin a declaration, after any modifiers.
const DECLARATIONS: &[&str] = &["theorem", "lemma", "example", "def", "instance", "abbrev", "opaque"];
const MODIFIERS: &[&str] = &["private", "protected", "noncomputable", "partial", "unsafe", "nonrec"];

/// The line (counted from one) of the declaration that line `line` is in.
fn owner(lines: &[&str], line: usize) -> Option<usize> {
    (1..=line.min(lines.len()))
        .rev()
        .find(|&at| declaration(lines[at - 1]).is_some())
}

/// The kind and name a line declares, if it starts a declaration.
fn declaration(line: &str) -> Option<(&str, Option<&str>)> {
    let mut rest = line.trim_start();
    // `@[simp] theorem …`
    while let Some(after) = rest.strip_prefix("@[") {
        rest = after.split_once(']').map_or("", |(_, next)| next).trim_start();
    }
    let mut words = rest.split_whitespace().skip_while(|word| MODIFIERS.contains(word));
    let kind = words.next().filter(|word| DECLARATIONS.contains(word))?;
    let name = words
        .next()
        .filter(|_| kind != "example" && kind != "instance")
        .map(|name| name.trim_end_matches(':'));
    Some((kind, name))
}

fn proof(lines: &[&str], owner: Option<usize>, steps: &[Step]) -> Value {
    let (kind, name) = owner
        .and_then(|line| declaration(lines[line - 1]))
        .unwrap_or(("proof", None));
    let depths: Vec<usize> = steps
        .iter()
        .enumerate()
        .map(|(at, step)| {
            steps[..at]
                .iter()
                .filter(|outer| outer.start <= step.start && step.end <= outer.end && outer.end > outer.start)
                .count()
        })
        .collect();
    // The proof is done when its last outermost step leaves nothing.
    let complete = steps
        .iter()
        .zip(&depths)
        .rev()
        .find(|(_, depth)| **depth == 0)
        .is_some_and(|(step, _)| step.status.as_deref() == Some("Completed"));
    json!({
        "kind": kind,
        "name": name,
        "line": owner,
        "complete": complete,
        "steps": steps.iter().enumerate().map(|(at, step)| {
            let parent = depths.get(at + 1).is_some_and(|next| *next > depths[at]);
            json!({
                "tactic": step.tactic,
                "line": step.start.0,
                "column": step.start.1 + 1,
                "depth": depths[at],
                "before": step.before,
                "after": step.after,
                "status": step.status,
                "error": step.error,
                "result": result(step, parent),
            })
        }).collect::<Vec<_>>(),
    })
}

/// What a step did, in a word: `closed` its goal, left it to `sorry`,
/// `changed` the goals, failed with an `error` when replayed, or is a step
/// with steps `inside` it, which show what it did. `null` when unknown.
fn result(step: &Step, parent: bool) -> Option<&'static str> {
    if parent {
        return Some("inside");
    }
    if step.error.is_some() {
        return Some("error");
    }
    let after = step.after.as_ref()?;
    Some(match (after.is_empty(), step.status.as_deref()) {
        (true, Some("Completed")) => "closed",
        (true, _) => "sorry",
        (false, _) => "changed",
    })
}

/// What a step changed: the hypothesis and goal lines it took away (`-`)
/// and the ones it brought (`+`), in the order they are shown. Lines both
/// before and after are left out.
pub fn changes(before: &[String], after: &[String]) -> Vec<(char, String)> {
    let lines = |goals: &[String]| -> Vec<String> {
        goals
            .iter()
            .flat_map(|goal| goal.lines().map(str::to_string).collect::<Vec<_>>())
            .collect()
    };
    let (before, after) = (lines(before), lines(after));
    let mut changes: Vec<(char, String)> = before
        .iter()
        .filter(|line| !after.contains(line))
        .map(|line| ('-', line.clone()))
        .collect();
    changes.extend(
        after
            .iter()
            .filter(|line| !before.contains(line))
            .map(|line| ('+', line.clone())),
    );
    changes
}

/// The heading of a proof: `theorem add_zero · proved in 4 steps`.
pub fn heading(proof: &Value) -> String {
    let kind = proof.get("kind").and_then(Value::as_str).unwrap_or("proof");
    let name = proof.get("name").and_then(Value::as_str);
    let steps = proof.get("steps").and_then(Value::as_array).map_or(0, Vec::len);
    let plural = if steps == 1 { "" } else { "s" };
    let done = if proof.get("complete").and_then(Value::as_bool) == Some(true) {
        format!("proved in {steps} step{plural}")
    } else {
        format!("{steps} step{plural}, not finished")
    };
    match name {
        Some(name) => format!("{kind} {name} · {done}"),
        None => format!("{kind} · {done}"),
    }
}

/// The first line of a tactic, with `…` when there is more.
pub fn tactic_line(tactic: &str) -> String {
    let mut lines = tactic.lines();
    let first = lines.next().unwrap_or_default().trim_end();
    if lines.next().is_some() {
        format!("{first} …")
    } else {
        first.to_string()
    }
}

/// The proofs as text, for anything that cannot draw them.
fn plain(value: &Value) -> String {
    let mut text = String::new();
    for proof in value.get("proofs").and_then(Value::as_array).into_iter().flatten() {
        text.push_str(&heading(proof));
        text.push('\n');
        for (at, step) in proof
            .get("steps")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .enumerate()
        {
            let depth = step.get("depth").and_then(Value::as_u64).unwrap_or(0) as usize;
            let pad = "  ".repeat(depth);
            let tactic = step.get("tactic").and_then(Value::as_str).unwrap_or_default();
            text.push_str(&format!("{pad}{}. {}\n", at + 1, tactic_line(tactic)));
            let goals = |key: &str| -> Option<Vec<String>> {
                step.get(key)?
                    .as_array()
                    .map(|goals| goals.iter().filter_map(Value::as_str).map(str::to_string).collect())
            };
            let before = goals("before").unwrap_or_default();
            for line in before.iter().flat_map(|goal| goal.lines()) {
                text.push_str(&format!("{pad}     {line}\n"));
            }
            match step.get("result").and_then(Value::as_str) {
                Some("closed") => text.push_str(&format!("{pad}   ✓ goal closed\n")),
                Some("sorry") => text.push_str(&format!("{pad}   ⚠ goal left open\n")),
                Some("error") => {
                    let error = step.get("error").and_then(Value::as_str).unwrap_or_default();
                    text.push_str(&format!("{pad}   ✗ {}\n", error.lines().next().unwrap_or_default()));
                }
                Some("changed") => {
                    for (sign, line) in changes(&before, &goals("after").unwrap_or_default()) {
                        text.push_str(&format!("{pad}   {sign} {line}\n"));
                    }
                }
                _ => {}
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODE: &str = "theorem add_zero_left (n : Nat) : 0 + n = n := by\n  induction n with\n  | zero => rfl\n  | succ k ih =>\n    rw [Nat.add_succ]\n    rw [ih]\n\n@[simp] private theorem swap (p q : Prop) (h : p ∧ q) : q ∧ p := by\n  exact ⟨h.2, h.1⟩";

    fn tactic(text: &str, from: (u64, u64), to: (u64, u64), goals: &str) -> Value {
        json!({"tactic": text, "pos": {"line": from.0, "column": from.1},
               "endPos": {"line": to.0, "column": to.1}, "goals": goals, "proofState": 0})
    }

    #[test]
    fn steps_nest_and_group_by_declaration() {
        let tactics = [
            tactic(
                "induction n with\n| zero => rfl",
                (2, 2),
                (6, 11),
                "n : Nat\n⊢ 0 + n = n",
            ),
            tactic("rfl", (3, 12), (3, 15), "case zero\n⊢ 0 + 0 = 0"),
            tactic(
                "rw [ih]",
                (6, 4),
                (6, 11),
                "case succ\nih : 0 + k = k\n⊢ (0 + k).succ = k + 1",
            ),
            tactic("exact ⟨h.2, h.1⟩", (9, 2), (9, 18), "p q : Prop\nh : p ∧ q\n⊢ q ∧ p"),
        ];
        let done = Some(json!({"proofStatus": "Completed", "goals": []}));
        let replays = [done.clone(), done.clone(), done.clone(), Some(json!({"message": "no"}))];
        let bundle = bundle(CODE, &tactics, &replays).unwrap();
        let proofs = bundle[PROOF]["proofs"].as_array().unwrap();
        assert_eq!(proofs.len(), 2);
        assert_eq!(proofs[0]["name"], "add_zero_left");
        assert_eq!(proofs[0]["complete"], true);
        let depths: Vec<u64> = proofs[0]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["depth"].as_u64().unwrap())
            .collect();
        assert_eq!(depths, [0, 1, 1]);
        assert_eq!(proofs[1]["name"], "swap");
        assert_eq!(proofs[1]["complete"], false);
        assert_eq!(proofs[1]["steps"][0]["error"], "no");
        let text = bundle["text/plain"].as_str().unwrap();
        assert!(text.starts_with("theorem add_zero_left · proved in 3 steps\n1. induction n with …\n"));
        // The induction's arms show what it did; it shows no result itself.
        assert!(text.contains("⊢ 0 + n = n\n  2. rfl"), "{text}");
        assert_eq!(proofs[0]["steps"][0]["result"], "inside");
        assert_eq!(proofs[1]["steps"][0]["result"], "error");
        assert!(text.contains("  2. rfl\n       case zero\n       ⊢ 0 + 0 = 0\n     ✓ goal closed\n"));
    }

    #[test]
    fn changes_are_what_went_and_what_came() {
        let before = vec!["p q : Prop\nh : p ∧ q\n⊢ q ∧ p".to_string()];
        let after = vec!["p q : Prop\nhp : p\nhq : q\n⊢ q ∧ p".to_string()];
        assert_eq!(
            changes(&before, &after),
            vec![
                ('-', "h : p ∧ q".to_string()),
                ('+', "hp : p".to_string()),
                ('+', "hq : q".to_string())
            ]
        );
    }

    #[test]
    fn declarations_are_read_past_modifiers() {
        assert_eq!(declaration("theorem foo : True"), Some(("theorem", Some("foo"))));
        assert_eq!(declaration("@[simp] private lemma bar:"), Some(("lemma", Some("bar"))));
        assert_eq!(declaration("example : 1 = 1 := rfl"), Some(("example", None)));
        assert_eq!(declaration("  exact foo"), None);
        assert_eq!(
            heading(&json!({"kind": "example", "steps": [1], "complete": true})),
            "example · proved in 1 step"
        );
    }
}
