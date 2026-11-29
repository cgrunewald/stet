//! Lean 4 through the Lean REPL (`leanprover-community/repl`).
//!
//! The REPL reads JSON commands on stdin, each followed by a blank line, and
//! answers each the same way. A command is Lean source and, optionally, the
//! environment to elaborate it in; the answer carries the messages Lean gave
//! (`#eval` output, errors, warnings), the goals left at each `sorry`, and
//! the number of the environment it ended in. Handing that number to the
//! next command is what carries definitions from one cell to the next.
//!
//! Lean, unlike Python, will not define a name twice. So the worker keeps the
//! chain of runs, each with the environment it started from and the one it
//! ended in, and the cell it came from when the caller named one: a cell
//! run again starts from the environment it started from last time, and the
//! runs after it in the chain are forgotten, as an edit in a Lean file
//! re-elaborates everything below it. A cell that begins with `import`
//! starts the chain afresh, since imports only go in an empty environment.
//!
//! A cell marked `.steps` also gets its proofs shown step by step: see
//! [`crate::proof`].
//!
//! The REPL cannot be interrupted, so interrupting it kills it and starts a
//! new one: every definition is gone, as after a restart.
//!
//! Inside a Lake project (a `lakefile.lean` or `lakefile.toml` above the
//! working directory) the REPL runs under `lake env`, so the project's
//! dependencies, Mathlib among them, can be imported. The REPL must be built
//! for the project's Lean version.

use crate::kernel::{Cell, Command, Emit, Event, RunId, Status, aborted};
use crate::output::Output;
use crate::spec::{Backend, Spec};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

/// How long the REPL may take to answer its first, empty command.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How much of the REPL's stderr is kept, to explain why it died.
const STDERR_KEPT: usize = 4096;
/// The files that mark a Lake project's root.
const LAKEFILES: &[&str] = &["lakefile.lean", "lakefile.toml"];

pub(crate) fn work(spec: Spec, cwd: PathBuf, mut inbox: UnboundedReceiver<Command>, emit: Emit) {
    let Backend::Lean { repl } = spec.backend.clone() else {
        return;
    };
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(error) => return emit.send(Event::Died(format!("could not start the Lean REPL: {error}"))),
    };
    let ready = Event::Ready {
        language: spec.language.clone(),
        implementation: spec.name.clone(),
        banner: String::new(),
    };
    runtime.block_on(async move {
        let mut queue: VecDeque<Run> = VecDeque::new();
        loop {
            let mut session = match Session::launch(&repl, &cwd).await {
                Ok(session) => session,
                Err(why) => {
                    emit.send(Event::Died(why));
                    // Nothing to run on until the writer restarts it.
                    loop {
                        match inbox.recv().await {
                            Some(Command::Restart) => break,
                            Some(Command::Execute(run, ..)) => emit.send(aborted(run)),
                            Some(Command::Interrupt) => {}
                            Some(Command::Shutdown) | None => return,
                        }
                    }
                    continue;
                }
            };
            emit.send(ready.clone());
            let ended = session.serve(&mut inbox, &mut queue, &emit).await;
            session.kill();
            for run in queue.drain(..) {
                emit.send(aborted(run.id));
            }
            // Whatever the cells defined went with the REPL.
            let lost: Vec<u64> = session.chain.0.iter().filter_map(|link| link.cell).collect();
            if !lost.is_empty() && !matches!(ended, Ended::Shutdown) {
                emit.send(Event::Forgotten(lost));
            }
            match ended {
                Ended::Restart => {}
                Ended::Shutdown => return,
                Ended::Died(why) => {
                    emit.send(Event::Died(why));
                    loop {
                        match inbox.recv().await {
                            Some(Command::Restart) => break,
                            Some(Command::Execute(run, ..)) => emit.send(aborted(run)),
                            Some(Command::Interrupt) => {}
                            Some(Command::Shutdown) | None => return,
                        }
                    }
                }
            }
        }
    });
}

struct Run {
    id: RunId,
    code: String,
    quiet: bool,
    cell: Option<u64>,
    /// Show the cell's proofs step by step.
    steps: bool,
}

impl Run {
    fn new(id: RunId, code: String, quiet: bool, cell: Option<Cell>) -> Run {
        let steps = cell
            .as_ref()
            .is_some_and(|cell| cell.classes.iter().any(|class| class == "steps"));
        Run {
            id,
            code,
            quiet,
            cell: cell.map(|cell| cell.key),
            steps,
        }
    }
}

/// One run in the chain of environments.
#[derive(Clone, Debug, PartialEq)]
struct Link {
    cell: Option<u64>,
    /// The environment it ran in; `None` for an empty one.
    before: Option<u64>,
    after: u64,
}

/// The runs whose definitions are in the current environment, oldest first.
#[derive(Default, Debug)]
struct Chain(Vec<Link>);

impl Chain {
    /// The environment `code` from `cell` should run in, and the other
    /// cells whose work that leaves behind. Unless the run is quiet, the
    /// chain is cut back to where it will hang.
    fn base(&mut self, code: &str, cell: Option<u64>, quiet: bool) -> (Option<u64>, Vec<u64>) {
        let (cut, before) = if imports(code) {
            (0, None)
        } else if let Some(at) = cell.and_then(|cell| self.0.iter().position(|link| link.cell == Some(cell))) {
            (at, self.0[at].before)
        } else {
            return (self.0.last().map(|link| link.after), Vec::new());
        };
        if quiet {
            return (before, Vec::new());
        }
        let forgotten = self
            .0
            .drain(cut..)
            .filter_map(|link| link.cell)
            .filter(|&gone| Some(gone) != cell);
        (before, forgotten.collect())
    }

    fn push(&mut self, cell: Option<u64>, before: Option<u64>, after: u64) {
        self.0.push(Link { cell, before, after });
    }
}

/// Whether Lean source begins with `import` (or `prelude`), past blank
/// lines and comments: it can only run in an empty environment.
fn imports(code: &str) -> bool {
    let mut rest = code;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, next)| next);
        } else if rest.starts_with("/-") {
            rest = skip_block_comment(rest);
        } else {
            break;
        }
    }
    let word = rest.split(|c: char| c.is_whitespace()).next().unwrap_or("");
    word == "import" || word == "prelude"
}

/// `text` past the block comment it starts with. Lean's block comments nest.
fn skip_block_comment(text: &str) -> &str {
    let mut depth = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match (c, chars.peek().map(|&(_, next)| next)) {
            ('/', Some('-')) => {
                depth += 1;
                chars.next();
            }
            ('-', Some('/')) => {
                depth -= 1;
                chars.next();
                if depth == 0 {
                    return &text[at + 2..];
                }
            }
            _ => {}
        }
    }
    ""
}

/// The imports `code` begins with, as one key (`""` for none), and where
/// they end: everything before that is imports, blank lines and comments.
fn header(code: &str) -> (String, usize) {
    let mut key = Vec::new();
    let mut end = 0;
    let mut rest = code;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map_or("", |(_, next)| next);
            continue;
        }
        if rest.starts_with("/-") {
            rest = skip_block_comment(rest);
            continue;
        }
        let word = rest.split(|c: char| c.is_whitespace()).next().unwrap_or("");
        if word != "import" && word != "prelude" {
            break;
        }
        let (line, next) = rest.split_once('\n').unwrap_or((rest, ""));
        key.push(line.trim_end().to_string());
        rest = next;
        end = code.len() - rest.len();
    }
    (key.join("\n"), end)
}

/// `code` with its first `end` bytes (its imports) blanked to the newlines
/// in them, so what Lean says about the rest is on the cell's own lines.
fn without_header(code: &str, end: usize) -> String {
    let lines = code[..end].matches('\n').count();
    format!("{}{}", "\n".repeat(lines), &code[end..])
}

enum Ended {
    Restart,
    Shutdown,
    Died(String),
}

/// What happened while waiting for an answer.
enum Waited {
    Answer(Value),
    Interrupted,
    Ended(Ended),
}

struct Session {
    child: Child,
    pid: Option<u32>,
    stdin: ChildStdin,
    answers: UnboundedReceiver<Result<Value, String>>,
    stderr: Arc<Mutex<String>>,
    chain: Chain,
    count: usize,
    /// An environment with just these imports in it, by [`header`] key.
    /// Each one the REPL makes holds its own copy of every module imported
    /// (hundreds of megabytes even for `Init` alone) and is never freed, so
    /// a cell that starts afresh starts in one of these instead.
    bases: HashMap<String, u64>,
}

impl Session {
    async fn launch(repl: &Path, cwd: &Path) -> Result<Session, String> {
        let mut command = match (lake_root(cwd), lake()) {
            (Some(root), Some(lake)) => {
                let mut command = tokio::process::Command::new(lake);
                command.arg("-d").arg(root).arg("env").arg(repl);
                command
            }
            _ => tokio::process::Command::new(repl),
        };
        command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|error| format!("could not run {}: {error}", repl.display()))?;
        let pid = child.id();
        let stdin = child.stdin.take().ok_or("the Lean REPL has no stdin")?;
        let stdout = child.stdout.take().ok_or("the Lean REPL has no stdout")?;
        let (answer, answers) = unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let mut text = String::new();
            loop {
                match lines.next_line().await {
                    Ok(Some(line)) if line.trim().is_empty() => {
                        if text.trim().is_empty() {
                            continue;
                        }
                        let parsed = serde_json::from_str(&text).map_err(|error| format!("{error}: {text}"));
                        text.clear();
                        if answer.send(parsed).is_err() {
                            return;
                        }
                    }
                    Ok(Some(line)) => {
                        text.push_str(&line);
                        text.push('\n');
                    }
                    Ok(None) | Err(_) => {
                        // The last answer may end without its blank line.
                        if !text.trim().is_empty() {
                            let _ = answer.send(serde_json::from_str(&text).map_err(|error| error.to_string()));
                        }
                        return;
                    }
                }
            }
        });
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut pipe) = child.stderr.take() {
            let kept = stderr.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(read) = pipe.read(&mut buf).await {
                    if read == 0 {
                        break;
                    }
                    let mut kept = kept.lock().unwrap_or_else(|poison| poison.into_inner());
                    kept.push_str(&String::from_utf8_lossy(&buf[..read]));
                    if kept.len() > STDERR_KEPT {
                        let cut = kept.len() - STDERR_KEPT;
                        let cut = (cut..kept.len()).find(|&i| kept.is_char_boundary(i)).unwrap_or(0);
                        kept.drain(..cut);
                    }
                }
            });
        }
        let mut session = Session {
            child,
            pid,
            stdin,
            answers,
            stderr,
            chain: Chain::default(),
            count: 0,
            bases: HashMap::new(),
        };
        // An empty command: the REPL answers once Lean is loaded, and fails
        // here, not on the first cell, when it cannot run at all.
        session.send(&json!({ "cmd": "" })).await?;
        let answered = tokio::select! {
            answer = session.answers.recv() => answer,
            _ = tokio::time::sleep(START_TIMEOUT) => {
                session.kill();
                return Err(format!("the Lean REPL did not answer within {}s", START_TIMEOUT.as_secs()));
            }
        };
        match answered {
            Some(Ok(answer)) => {
                if let Some(env) = answer.get("env").and_then(Value::as_u64) {
                    session.bases.insert(String::new(), env);
                }
                Ok(session)
            }
            Some(Err(garbled)) => {
                session.kill();
                Err(format!("the Lean REPL said something that is not JSON: {garbled}"))
            }
            None => {
                let _ = session.child.wait().await;
                Err(session.why_dead("the Lean REPL exited while starting"))
            }
        }
    }

    async fn send(&mut self, command: &Value) -> Result<(), String> {
        let mut text = command.to_string();
        text.push_str("\n\n");
        self.stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|error| self.why_dead(&format!("could not write to the Lean REPL: {error}")))?;
        self.stdin.flush().await.map_err(|error| error.to_string())
    }

    async fn serve(&mut self, inbox: &mut UnboundedReceiver<Command>, queue: &mut VecDeque<Run>, emit: &Emit) -> Ended {
        loop {
            let run = match queue.pop_front() {
                Some(run) => run,
                None => match inbox.recv().await {
                    Some(Command::Execute(id, code, quiet, cell)) => Run::new(id, code, quiet, cell),
                    Some(Command::Interrupt) => continue,
                    Some(Command::Restart) => return Ended::Restart,
                    Some(Command::Shutdown) | None => return Ended::Shutdown,
                },
            };
            if let Some(ended) = self.execute(run, inbox, queue, emit).await {
                return ended;
            }
        }
    }

    /// Run one command. `Some` when the session is over.
    async fn execute(
        &mut self,
        run: Run,
        inbox: &mut UnboundedReceiver<Command>,
        queue: &mut VecDeque<Run>,
        emit: &Emit,
    ) -> Option<Ended> {
        let (before, forgotten) = self.chain.base(&run.code, run.cell, run.quiet);
        if !forgotten.is_empty() {
            emit.send(Event::Forgotten(forgotten));
        }
        // A cell that starts afresh starts in the environment its imports
        // made the first time; imports that fail run with the cell, so it
        // shows what went wrong.
        let (before, code) = match before {
            Some(env) => (Some(env), run.code.clone()),
            None => {
                let (key, end) = header(&run.code);
                match self.base(&key, inbox, queue).await {
                    Ok(Some(env)) => (Some(env), without_header(&run.code, end)),
                    Ok(None) => (None, run.code.clone()),
                    Err(waited) => {
                        let stopped = Event::Finished {
                            run: run.id,
                            status: Status::Error,
                            count: None,
                            took: None,
                        };
                        return self.cut_short(run.id, waited, stopped, emit);
                    }
                }
            }
        };
        let mut command = json!({ "cmd": code });
        if let Some(env) = before {
            command["env"] = json!(env);
        }
        if run.steps {
            command["allTactics"] = json!(true);
        }
        let began = std::time::Instant::now();
        emit.send(Event::Started(run.id));
        if let Err(why) = self.send(&command).await {
            emit.send(aborted(run.id));
            return Some(Ended::Died(why));
        }
        let finish = |status: Status, count: Option<usize>| Event::Finished {
            run: run.id,
            status,
            count,
            took: Some(began.elapsed()),
        };
        match self.wait(inbox, queue).await {
            Waited::Answer(answer) => {
                let (outputs, failed) = outputs(&answer, !run.steps);
                for output in outputs {
                    emit.send(Event::Output(run.id, output));
                }
                if run.steps {
                    match self.steps(&run.code, &answer, inbox, queue).await {
                        Ok(Some(bundle)) => emit.send(Event::Output(run.id, Output::Display(bundle))),
                        Ok(None) => {}
                        Err(waited) => return self.cut_short(run.id, waited, finish(Status::Error, None), emit),
                    }
                }
                let env = answer.get("env").and_then(Value::as_u64);
                if let (false, Some(after)) = (run.quiet, env) {
                    self.chain.push(run.cell, before, after);
                }
                let count = (!run.quiet).then(|| {
                    self.count += 1;
                    self.count
                });
                if failed {
                    emit.send(finish(Status::Error, count));
                    // As a kernel does: what was queued behind a failure is dropped.
                    for queued in queue.drain(..) {
                        emit.send(aborted(queued.id));
                    }
                } else {
                    emit.send(finish(Status::Ok, count));
                }
                None
            }
            waited => self.cut_short(run.id, waited, finish(Status::Error, None), emit),
        }
    }

    /// A run that ended without its answer: interrupted, or the session is over.
    /// The environment with just the imports `key` names, made once.
    /// `None` when Lean could not import them.
    async fn base(
        &mut self,
        key: &str,
        inbox: &mut UnboundedReceiver<Command>,
        queue: &mut VecDeque<Run>,
    ) -> Result<Option<u64>, Waited> {
        if let Some(&env) = self.bases.get(key) {
            return Ok(Some(env));
        }
        if let Err(why) = self.send(&json!({ "cmd": key })).await {
            return Err(Waited::Ended(Ended::Died(why)));
        }
        let answer = match self.wait(inbox, queue).await {
            Waited::Answer(answer) => answer,
            waited => return Err(waited),
        };
        let (_, failed) = outputs(&answer, false);
        let env = answer.get("env").and_then(Value::as_u64).filter(|_| !failed);
        if let Some(env) = env {
            self.bases.insert(key.to_string(), env);
        }
        Ok(env)
    }

    fn cut_short(&self, run: RunId, waited: Waited, interrupted: Event, emit: &Emit) -> Option<Ended> {
        match waited {
            Waited::Interrupted => {
                emit.send(Event::Output(
                    run,
                    failure(
                        "KeyboardInterrupt",
                        "interrupted: the Lean REPL was restarted, so run the cells above again",
                    ),
                ));
                emit.send(interrupted);
                Some(Ended::Restart)
            }
            Waited::Ended(ended) => {
                emit.send(aborted(run));
                Some(ended)
            }
            Waited::Answer(_) => None,
        }
    }

    /// The cell's proofs step by step: each tactic Lean listed, run again on
    /// the proof state it ran in to see the goals it left.
    async fn steps(
        &mut self,
        code: &str,
        answer: &Value,
        inbox: &mut UnboundedReceiver<Command>,
        queue: &mut VecDeque<Run>,
    ) -> Result<Option<crate::output::Bundle>, Waited> {
        let tactics: &[Value] = answer
            .get("tactics")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice);
        let mut replays = Vec::with_capacity(tactics.len());
        for tactic in tactics {
            let (Some(text), Some(state)) = (
                tactic.get("tactic").and_then(Value::as_str),
                tactic.get("proofState").and_then(Value::as_u64),
            ) else {
                replays.push(None);
                continue;
            };
            if let Err(why) = self.send(&json!({ "tactic": text, "proofState": state })).await {
                return Err(Waited::Ended(Ended::Died(why)));
            }
            match self.wait(inbox, queue).await {
                Waited::Answer(replay) => replays.push(Some(replay)),
                waited => return Err(waited),
            }
        }
        Ok(crate::proof::bundle(code, tactics, &replays))
    }

    /// Wait for the answer to the command in flight, queueing runs asked
    /// for meanwhile.
    async fn wait(&mut self, inbox: &mut UnboundedReceiver<Command>, queue: &mut VecDeque<Run>) -> Waited {
        loop {
            tokio::select! {
                answer = self.answers.recv() => return match answer {
                    Some(Ok(answer)) => Waited::Answer(answer),
                    Some(Err(garbled)) => Waited::Ended(Ended::Died(format!("the Lean REPL said something that is not JSON: {garbled}"))),
                    None => {
                        let _ = self.child.wait().await;
                        Waited::Ended(Ended::Died(self.why_dead("the Lean REPL exited")))
                    }
                },
                command = inbox.recv() => match command {
                    Some(Command::Execute(id, code, quiet, cell)) => queue.push_back(Run::new(id, code, quiet, cell)),
                    Some(Command::Interrupt) => return Waited::Interrupted,
                    Some(Command::Restart) => return Waited::Ended(Ended::Restart),
                    Some(Command::Shutdown) | None => return Waited::Ended(Ended::Shutdown),
                },
            }
        }
    }

    fn why_dead(&self, what: &str) -> String {
        let stderr = self.stderr.lock().unwrap_or_else(|poison| poison.into_inner());
        match stderr.trim() {
            "" => what.to_string(),
            said => format!("{what}: {said}"),
        }
    }

    /// Kill the REPL and whatever it started (`lake env` runs it as a child).
    fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            // SAFETY: signals the process group made for this REPL; no memory is involved.
            unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
        }
        let _ = self.child.start_kill();
    }
}

/// The Lake project `dir` is in: the nearest directory at or above it with a
/// lakefile.
fn lake_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|dir| LAKEFILES.iter().any(|name| dir.join(name).is_file()))
        .map(Path::to_path_buf)
}

/// `lake` on the `PATH`.
fn lake() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join("lake"))
        .find(|candidate| candidate.is_file())
}

/// What an answer shows, and whether Lean reported an error. `sorries`
/// adds the goal left at each `sorry`; a cell shown step by step has them
/// in its steps.
fn outputs(answer: &Value, sorries: bool) -> (Vec<Output>, bool) {
    let mut outputs = Vec::new();
    let mut failed = false;
    // The REPL could not take the command at all (an unknown environment).
    if let Some(message) = answer.get("message").and_then(Value::as_str) {
        outputs.push(failure("ReplError", message));
        failed = true;
    }
    for message in answer.get("messages").and_then(Value::as_array).into_iter().flatten() {
        let data = message.get("data").and_then(Value::as_str).unwrap_or_default();
        let at = position(message.get("pos"));
        match message.get("severity").and_then(Value::as_str) {
            Some("error") => {
                outputs.push(failure(&format!("error at {at}"), data));
                failed = true;
            }
            Some("warning") => outputs.push(Output::Stream {
                stderr: true,
                text: line(&format!("warning at {at}: {data}")),
            }),
            _ => outputs.push(Output::Stream {
                stderr: false,
                text: line(data),
            }),
        }
    }
    let sorries = answer.get("sorries").and_then(Value::as_array).filter(|_| sorries);
    for sorry in sorries.into_iter().flatten() {
        let goal = sorry.get("goal").and_then(Value::as_str).unwrap_or_default();
        let at = position(sorry.get("pos"));
        outputs.push(Output::Stream {
            stderr: false,
            text: line(&format!("goal at {at}:\n{goal}")),
        });
    }
    (outputs, failed)
}

/// `line:column`, both counted from one, as editors show them. The REPL
/// counts lines from one and columns from zero.
fn position(pos: Option<&Value>) -> String {
    let get = |key: &str| pos.and_then(|pos| pos.get(key)).and_then(Value::as_u64);
    match (get("line"), get("column")) {
        (Some(line), Some(column)) => format!("{line}:{}", column + 1),
        (Some(line), None) => line.to_string(),
        _ => "?".to_string(),
    }
}

fn line(text: &str) -> String {
    let mut text = text.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn failure(name: &str, value: &str) -> Output {
    Output::Error {
        name: name.to_string(),
        value: value.to_string(),
        traceback: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_are_seen_past_comments() {
        assert!(imports("import Mathlib\n#eval 1"));
        assert!(imports("\n-- a note\n/- a /- nested -/ block -/\nimport Std"));
        assert!(imports("prelude\nimport Init.Core"));
        assert!(!imports("def importance := 1"));
        assert!(!imports("-- import Mathlib\n#eval 1"));
        assert!(!imports("/- import Mathlib -/ #eval 1"));
        assert!(!imports(""));
    }

    #[test]
    fn a_header_is_its_imports_and_where_they_end() {
        assert_eq!(header("#eval 1"), (String::new(), 0));
        let code = "-- notes\nimport Mathlib\n/- more -/\nimport Std.Data  \n\ndef x := 1\n";
        let (key, end) = header(code);
        assert_eq!(key, "import Mathlib\nimport Std.Data");
        assert_eq!(&code[end..], "\ndef x := 1\n");
        assert_eq!(without_header(code, end), "\n\n\n\n\ndef x := 1\n");
        assert_eq!(header("import Init").0, "import Init");
    }

    #[test]
    fn a_cell_run_again_starts_where_it_started_before() {
        let mut chain = Chain::default();
        assert_eq!(chain.base("def a := 1", Some(1), false), (None, vec![]));
        chain.push(Some(1), None, 0);
        assert_eq!(chain.base("def b := 2", Some(2), false), (Some(0), vec![]));
        chain.push(Some(2), Some(0), 1);
        assert_eq!(chain.base("def c := 3", Some(3), false), (Some(1), vec![]));
        chain.push(Some(3), Some(1), 2);

        // Cell 2 again: from where it began, and cell 3 is forgotten.
        assert_eq!(chain.base("def b := 20", Some(2), false), (Some(0), vec![3]));
        assert_eq!(chain.0.len(), 1);
        chain.push(Some(2), Some(0), 3);

        // A quiet look changes nothing.
        assert_eq!(chain.base("#check b", None, true), (Some(3), vec![]));
        assert_eq!(chain.base("#check b", Some(1), true), (None, vec![]));
        assert_eq!(chain.0.len(), 2);

        // Imports start over, and everything else is forgotten.
        assert_eq!(chain.base("import Std", Some(1), false), (None, vec![2]));
        assert!(chain.0.is_empty());
    }

    #[test]
    fn answers_become_outputs() {
        let answer = json!({
            "messages": [
                {"severity": "info", "pos": {"line": 2, "column": 0}, "data": "42"},
                {"severity": "warning", "pos": {"line": 3, "column": 8}, "data": "declaration uses `sorry`"},
                {"severity": "error", "pos": {"line": 5, "column": 19}, "data": "unsolved goals\n⊢ False"},
            ],
            "sorries": [{"proofState": 0, "pos": {"line": 4, "column": 2}, "goal": "⊢ f 1 = 2"}],
            "env": 3,
        });
        assert_eq!(outputs(&answer, false).0.len(), 3, "no goal at the sorry");
        let (outputs, failed) = outputs(&answer, true);
        assert!(failed);
        assert_eq!(
            outputs,
            vec![
                Output::Stream {
                    stderr: false,
                    text: "42\n".into()
                },
                Output::Stream {
                    stderr: true,
                    text: "warning at 3:9: declaration uses `sorry`\n".into()
                },
                failure("error at 5:20", "unsolved goals\n⊢ False"),
                Output::Stream {
                    stderr: false,
                    text: "goal at 4:3:\n⊢ f 1 = 2\n".into()
                },
            ]
        );
        let (outputs, failed) = outputs_of(json!({"message": "Unknown environment."}));
        assert!(failed);
        assert_eq!(outputs, vec![failure("ReplError", "Unknown environment.")]);
        assert_eq!(outputs_of(json!({"env": 0})), (vec![], false));
    }

    fn outputs_of(answer: Value) -> (Vec<Output>, bool) {
        outputs(&answer, true)
    }

    #[test]
    fn the_lake_root_is_the_nearest_lakefile() {
        let dir = std::env::temp_dir().join(format!("stet-lake-{}", std::process::id()));
        let deep = dir.join("Notes/deeper");
        std::fs::create_dir_all(&deep).unwrap();
        assert_ne!(lake_root(&deep).as_deref(), Some(dir.as_path()));
        std::fs::write(dir.join("lakefile.toml"), "name = \"x\"").unwrap();
        assert_eq!(lake_root(&deep).as_deref(), Some(dir.as_path()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
