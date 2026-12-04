//! The Lean REPL, where one is installed (`$STET_LEAN_REPL`, or `lean-repl`
//! or `repl` on the `PATH`), and the `lean` runner where Lean is. Skipped,
//! with a note, where they are missing.

#![cfg(unix)]

use std::sync::Arc;
use std::time::{Duration, Instant};
use stet_kernel::{Event, Kernel, Output, RunId, Status};

const WAIT: Duration = Duration::from_secs(60);

fn lean(keeps_state: bool) -> Option<Kernel> {
    let specs = stet_kernel::kernelspecs();
    let Some(spec) = specs
        .iter()
        .find(|spec| spec.language == "lean" && spec.keeps_state == keeps_state)
    else {
        eprintln!("skipped: no Lean {}", if keeps_state { "REPL" } else { "on the PATH" });
        return None;
    };
    let kernel = Kernel::start(spec, &std::env::temp_dir(), Arc::new(|| {}));
    match kernel.next_event(WAIT) {
        Some(Event::Ready { .. }) => Some(kernel),
        other => panic!("Lean not ready: {other:?}"),
    }
}

fn events(kernel: &Kernel, run: RunId) -> Vec<Event> {
    let mut seen = Vec::new();
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if let Some(event) = kernel.next_event(Duration::from_millis(200)) {
            let done = matches!(event, Event::Finished { run: id, .. } if id == run);
            seen.push(event);
            if done {
                return seen;
            }
        }
    }
    panic!("run {run} never finished: {seen:?}");
}

fn status(events: &[Event]) -> Status {
    match events.last() {
        Some(Event::Finished { status, .. }) => *status,
        other => panic!("not finished: {other:?}"),
    }
}

fn stdout(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Output(_, Output::Stream { stderr: false, text }) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn errors(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Output(_, Output::Error { name, value, .. }) => Some(format!("{name}: {value}")),
            _ => None,
        })
        .collect()
}

#[test]
fn the_repl_keeps_definitions_from_cell_to_cell() {
    let Some(kernel) = lean(true) else { return };
    let first = events(
        &kernel,
        kernel.execute_cell("def f (n : Nat) := n * 2\n#eval f 21", 1, &[]),
    );
    assert_eq!(status(&first), Status::Ok);
    assert_eq!(stdout(&first), "42\n");

    let second = events(&kernel, kernel.execute_cell("#eval f 5", 2, &[]));
    assert_eq!(stdout(&second), "10\n");

    // The first cell, edited and run again: no "already declared".
    let again = events(
        &kernel,
        kernel.execute_cell("def f (n : Nat) := n * 3\n#eval f 1", 1, &[]),
    );
    assert_eq!(status(&again), Status::Ok, "{again:?}");
    assert_eq!(stdout(&again), "3\n");

    let broken = events(&kernel, kernel.execute_cell("example : 1 = 2 := by\n  simp", 3, &[]));
    assert_eq!(status(&broken), Status::Error);
    let said = errors(&broken);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("error at 1:"), "{said:?}");

    let sorry = events(
        &kernel,
        kernel.execute_cell("theorem t : f 1 = 3 := by\n  sorry", 4, &[]),
    );
    assert_eq!(status(&sorry), Status::Ok);
    assert!(stdout(&sorry).contains("goal at 2:3:\n⊢ f 1 = 3"), "{sorry:?}");

    // Cell 1 again: cells 3 and 4 hung on it (2 went with the first rerun), and are forgotten.
    let rerun = kernel.execute_cell("def f (n : Nat) := n * 3", 1, &[]);
    let rerun = events(&kernel, rerun);
    assert!(rerun.contains(&Event::Forgotten(vec![3, 4])), "{rerun:?}");

    // A restart forgets everything, and says which cells it had.
    kernel.restart();
    assert_eq!(kernel.next_event(WAIT), Some(Event::Forgotten(vec![1])));
    assert!(matches!(kernel.next_event(WAIT), Some(Event::Ready { .. })));
    let gone = events(&kernel, kernel.execute("#eval f 1"));
    assert_eq!(status(&gone), Status::Error);
    kernel.shutdown();
}

#[test]
fn a_failed_run_drops_the_runs_queued_behind_it() {
    let Some(kernel) = lean(true) else { return };
    let bad = kernel.execute("#eval nope");
    let behind = kernel.execute("#eval 1");
    assert_eq!(status(&events(&kernel, bad)), Status::Error);
    let rest = events(&kernel, behind);
    assert_eq!(status(&rest), Status::Aborted);
    kernel.shutdown();
}

#[test]
fn the_lean_runner_runs_each_cell_alone() {
    let specs = stet_kernel::kernelspecs();
    // The runner only shows when there is no REPL to take its place.
    if specs.iter().any(|spec| spec.language == "lean" && spec.keeps_state) {
        eprintln!("skipped: the Lean REPL takes the runner's place");
        return;
    }
    let Some(kernel) = lean(false) else { return };
    let ran = events(&kernel, kernel.execute("def f := 7\n#eval f * 6"));
    assert_eq!(status(&ran), Status::Ok);
    assert_eq!(stdout(&ran), "42\n");
    let alone = events(&kernel, kernel.execute("#eval f"));
    assert_eq!(status(&alone), Status::Error);
    kernel.shutdown();
}

#[test]
fn an_interrupt_starts_a_fresh_repl() {
    let Some(kernel) = lean(true) else { return };
    events(&kernel, kernel.execute_cell("def kept := 1", 7, &[]));
    let spin = kernel.execute("partial def spin (n : Nat) : Nat := spin (n + 1)\n#eval spin 0");
    let behind = kernel.execute("#eval 2");
    // Let it get going before stopping it.
    while !matches!(kernel.next_event(WAIT), Some(Event::Started(run)) if run == spin) {}
    std::thread::sleep(Duration::from_millis(300));
    kernel.interrupt();
    let stopped = events(&kernel, spin);
    assert_eq!(status(&stopped), Status::Error);
    assert!(errors(&stopped)[0].starts_with("KeyboardInterrupt"), "{stopped:?}");
    assert_eq!(status(&events(&kernel, behind)), Status::Aborted);
    assert_eq!(kernel.next_event(WAIT), Some(Event::Forgotten(vec![7])));
    assert!(matches!(kernel.next_event(WAIT), Some(Event::Ready { .. })));
    // The definitions went with the old REPL.
    assert_eq!(status(&events(&kernel, kernel.execute("#eval kept"))), Status::Error);
    kernel.shutdown();
}

#[test]
fn a_steps_cell_shows_its_proof_step_by_step() {
    let Some(kernel) = lean(true) else { return };
    let code = "theorem swap (p q : Prop) (h : p ∧ q) : q ∧ p := by\n  obtain ⟨hp, hq⟩ := h\n  exact ⟨hq, hp⟩";
    let ran = events(&kernel, kernel.execute_cell(code, 1, &["steps".to_string()]));
    assert_eq!(status(&ran), Status::Ok, "{ran:?}");
    let proof = ran
        .iter()
        .find_map(|event| match event {
            Event::Output(_, Output::Display(bundle)) => bundle.get(stet_kernel::PROOF).cloned(),
            _ => None,
        })
        .expect("a proof output");
    let proof = &proof["proofs"][0];
    assert_eq!(proof["name"], "swap");
    assert_eq!(proof["complete"], true);
    let steps = proof["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0]["tactic"], "obtain ⟨hp, hq⟩ := h");
    assert_eq!(steps[0]["before"][0], "p q : Prop\nh : p ∧ q\n⊢ q ∧ p");
    assert_eq!(steps[0]["after"][0], "p q : Prop\nhp : p\nhq : q\n⊢ q ∧ p");
    assert_eq!(steps[1]["after"], serde_json::json!([]));

    // Without the flag: no steps.
    let plain = events(&kernel, kernel.execute_cell(code, 2, &[]));
    assert!(
        !plain
            .iter()
            .any(|event| matches!(event, Event::Output(_, Output::Display(_))))
    );
    kernel.shutdown();
}

#[test]
fn a_cell_with_imports_runs_after_them_and_says_where_it_failed() {
    let Some(kernel) = lean(true) else { return };
    let code = "-- a note\nimport Init\n\n#eval \"a\" ++ \"b\"\n#eval (1 : String)";
    // Twice: the second run reuses the imports the first one made.
    for cell in [1, 1] {
        let ran = events(&kernel, kernel.execute_cell(code, cell, &[]));
        assert_eq!(stdout(&ran), "\"ab\"\n");
        let said = errors(&ran);
        assert!(said.len() == 1 && said[0].starts_with("error at 5:"), "{said:?}");
    }
    // The REPL takes an import it cannot find without a word, so the cell
    // fails on what it then lacks, as it did before imports were reused.
    let missing = events(&kernel, kernel.execute_cell("import No.Such.Module\n#eval 1", 2, &[]));
    assert_eq!(status(&missing), Status::Error);
}
