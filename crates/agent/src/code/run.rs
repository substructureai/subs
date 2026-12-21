use std::collections::{BTreeSet, HashMap};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};

use psychoscript::{
    Clock, Failure, FixedClock, HostError, HostFunction, HostResult, HostString, HostValue, Limits,
    Namespace, Outcome, ProgramOptions, Resolved, Runtime, SeededRandom,
};
use serde_json::Value;

use super::{CodeMode, TOOL_SEARCH};

/// A script, and what it runs with.
pub struct Script {
    pub code: String,
    /// What `Date` reads, in ms since the epoch.
    pub now: f64,
    /// What `Math.random` is seeded with.
    pub seed: u64,
    pub limits: CodeMode,
    /// The results its calls have, by their place among its calls, from 1,
    /// in the order they came.
    pub results: Vec<(usize, Result<Value, String>)>,
    /// What a call to a tool's path does, besides being asked: it is
    /// refused with why, or else it waits for its result.
    pub check: Check,
    /// The tools' paths, under `tools`.
    pub paths: Vec<Vec<String>>,
    /// What `tools.tool_search` answers a query with.
    pub search: Search,
}

pub type Check = Arc<dyn Fn(&[String], &Value) -> Result<(), String> + Send + Sync>;
pub type Search = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// A call a script made: its place among its calls, from 1, the tool's
/// path, and its input.
pub struct Asked {
    pub n: usize,
    pub path: Vec<String>,
    pub input: Value,
}

/// How a run ended.
pub enum End {
    Finished(String),
    Failed(String),
    /// It waits for the result of a call.
    Waits,
}

/// What a run of a script did: the calls it made, in order, and how it
/// ended.
pub struct Ran {
    pub asked: Vec<Asked>,
    pub end: End,
}

#[derive(Default)]
struct Shared {
    asked: Vec<Asked>,
    given: HashMap<usize, Result<Value, String>>,
    waiting: HashMap<usize, Waker>,
}

type State = Arc<Mutex<Shared>>;

/// Runs `script` from its start. Each result is given in turn, and the
/// script runs on until it waits for a result it has not been given, or
/// ends. A call waits until its result is given; one never given leaves
/// the run waiting. So a run makes the same calls each time it is given
/// the same results.
pub fn run(script: Script) -> Ran {
    let state = State::default();
    let limits = &script.limits;
    let runtime = Runtime::make()
        .offload(false)
        .clock(FixedClock::utc(script.now))
        .random(SeededRandom::new(script.seed))
        .limits(Limits {
            timeout_ms: Some(limits.timeout.max(1)),
            clock: Clock::ThreadCpu,
            max_heap_bytes: Some(limits.max_heap.max(1)),
            max_output_bytes: usize::try_from(limits.max_output).ok(),
            ..Limits::default()
        });
    let max = limits.max_tool_calls;
    let tools = tools(
        state.clone(),
        script.check,
        script.paths,
        script.search,
        max,
    );
    let runtime = runtime.globals(move |_| [("tools", HostValue::from(tools.clone()))]);
    let program = runtime.program(script.code.as_str(), &ProgramOptions::new());
    let mut running = pin!(program.run_async());
    let woken = Arc::new(Woken(AtomicBool::new(false)));
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);
    let mut advance = || loop {
        woken.0.store(false, Ordering::SeqCst);
        match running.as_mut().poll(&mut cx) {
            Poll::Ready(outcome) => return Some(outcome),
            Poll::Pending if woken.0.load(Ordering::SeqCst) => continue,
            Poll::Pending => return None,
        }
    };
    let mut ended = advance();
    for (n, result) in script.results {
        if ended.is_some() {
            break;
        }
        let waiting = {
            let mut shared = lock(&state);
            shared.given.insert(n, result);
            shared.waiting.remove(&n)
        };
        waiting.into_iter().for_each(Waker::wake);
        ended = advance();
    }
    let end = match ended {
        Some(Ok(outcome)) => end(&outcome, limits.max_output),
        Some(Err(interrupted)) => End::Failed(format!("Script failed.\n{interrupted:?}")),
        None => End::Waits,
    };
    let asked = std::mem::take(&mut lock(&state).asked);
    Ran { asked, end }
}

/// The `tools` namespace: each path a tool's, and `tool_search`.
fn tools(
    state: State,
    check: Check,
    paths: Vec<Vec<String>>,
    search: Search,
    max: u64,
) -> Namespace {
    let listed = paths.clone();
    let keys = move |under: &[HostString]| {
        let under: Vec<String> = under.iter().map(text).collect();
        let below = listed.iter().filter(|path| path.starts_with(&under));
        let keys = below.filter_map(|path| path.get(under.len()));
        let keys: BTreeSet<&String> = keys.collect();
        Ok(keys
            .into_iter()
            .map(|key| HostString::from(key.as_str()))
            .collect())
    };
    let resolve = move |path: &[HostString]| -> Resolved {
        let path: Vec<String> = path.iter().map(text).collect();
        if path == [TOOL_SEARCH] {
            let search = search.clone();
            return HostFunction::new(move |args, _: &_| -> HostResult {
                let query = args
                    .first()
                    .and_then(HostValue::to_json)
                    .unwrap_or_default();
                let query = query["query"].as_str().unwrap_or_default().to_owned();
                Ok(HostValue::from(search(&query)))
            })
            .into();
        }
        if !paths.contains(&path) {
            let named = format!("tools.{}", path.join("."));
            let missing = format!("There is no tool {named}. Find tools with tools.{TOOL_SEARCH}.");
            return Failure::missing(missing).into();
        }
        let (state, check) = (state.clone(), check.clone());
        HostFunction::new_async(move |args, _| {
            let input = args.first().and_then(HostValue::to_json);
            let input = input.unwrap_or_else(|| Value::Object(Default::default()));
            let checked = check(&path, &input);
            let asked = checked.and_then(|()| {
                let mut shared = lock(&state);
                let n = shared.asked.len() + 1;
                if n as u64 > max {
                    return Err(format!(
                        "A script makes at most {max} tool calls. Make fewer, or split the work \
                         over several scripts."
                    ));
                }
                let (path, input) = (path.clone(), input.clone());
                shared.asked.push(Asked { n, path, input });
                Ok(n)
            });
            let state = state.clone();
            std::future::poll_fn(move |cx| {
                let n = match &asked {
                    Ok(n) => *n,
                    Err(refused) => return Poll::Ready(Err(thrown(refused))),
                };
                let mut shared = lock(&state);
                match shared.given.get(&n) {
                    Some(Ok(value)) => Poll::Ready(Ok(HostValue::from_json(value))),
                    Some(Err(reason)) => Poll::Ready(Err(thrown(reason))),
                    None => {
                        shared.waiting.insert(n, cx.waker().clone());
                        Poll::Pending
                    }
                }
            })
        })
        .into()
    };
    Namespace::new(keys, resolve)
}

/// What a script that ended with `outcome` says: what it printed, then
/// what it returned, or why it failed.
fn end(outcome: &Outcome, max_output: u64) -> End {
    let printed = outcome.log_lines().join("\n");
    let printed = match printed.is_empty() {
        true => String::new(),
        false => format!("\nPrinted:\n{printed}"),
    };
    let cut = match outcome.truncated {
        true => format!("\n[Cut at {max_output} bytes. Print and return less.]"),
        false => String::new(),
    };
    match outcome.json() {
        Ok(Value::Null) if printed.is_empty() => End::Finished(format!(
            "Script finished. It printed and returned nothing.{cut}"
        )),
        Ok(Value::Null) => End::Finished(format!("Script finished.{printed}{cut}")),
        Ok(returned) => {
            let returned = match returned {
                Value::String(text) => text,
                value => value.to_string(),
            };
            End::Finished(format!(
                "Script finished.{printed}\nReturned:\n{returned}{cut}"
            ))
        }
        Err(failed) => {
            let message = failed.message_lossy();
            End::Failed(format!("Script failed.\n{message}{printed}{cut}"))
        }
    }
}

/// What a call throws: an `Error` with `message`, located at the call.
fn thrown(message: &str) -> HostValue {
    HostError::located("Error", message)
}

fn text(string: &HostString) -> String {
    string.to_string_lossy().into_owned()
}

fn lock(state: &State) -> std::sync::MutexGuard<'_, Shared> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the run was woken since it was last polled.
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}
