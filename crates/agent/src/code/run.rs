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

use super::CodeMode;
use crate::{TOOL_SEARCH, prompts};

/// A script, and what it runs with.
pub struct Script {
    pub code: String,
    /// What `Date` reads, in ms since the epoch.
    pub now: f64,
    /// What `Math.random` is seeded with.
    pub seed: u64,
    pub limits: CodeMode,
    /// The results its calls have, by their place among its calls, from 1,
    /// in the order they came, but its `tool_search` calls'.
    pub results: Vec<(usize, Result<Value, String>)>,
    /// What its `tool_search` calls found, by their place among its calls.
    pub searched: HashMap<usize, String>,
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
/// path, and its input; and what this run answered it with, if it did, as
/// it does a `tool_search` it has no result for.
pub struct Asked {
    pub n: usize,
    pub path: Vec<String>,
    pub input: Value,
    pub answer: Option<String>,
}

/// How a run ended.
pub enum End {
    Finished(String),
    Failed(String),
    /// It waits for the result of a call.
    Waits,
}

/// What a run of a script did: the calls it made, in order, the hashes of
/// the files it returned, and how it ended.
pub struct Ran {
    pub asked: Vec<Asked>,
    pub files: Vec<String>,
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
        (script.search, Arc::new(script.searched)),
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
    let mut files = Vec::new();
    let end = match ended {
        Some(Ok(outcome)) => {
            if let Ok(returned) = outcome.json() {
                hashes(&returned, &mut files);
            }
            end(&outcome, limits.max_output)
        }
        Some(Err(interrupted)) => {
            let interrupted = Err(format!("{interrupted:?}"));
            End::Failed(prompts::script_ended(&[], interrupted, None))
        }
        None => End::Waits,
    };
    let asked = std::mem::take(&mut lock(&state).asked);
    Ran { asked, files, end }
}

/// The `tools` namespace: each path a tool's, and `tool_search`.
fn tools(
    state: State,
    check: Check,
    paths: Vec<Vec<String>>,
    (search, searched): (Search, Arc<HashMap<usize, String>>),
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
            let (state, search, searched) = (state.clone(), search.clone(), searched.clone());
            let call = move |args: &[HostValue]| -> HostResult {
                let input = args.first().and_then(HostValue::to_json);
                let input = input.unwrap_or_else(|| Value::Object(Default::default()));
                let mut shared = lock(&state);
                let n = shared.asked.len() + 1;
                if n as u64 > max {
                    return Err(thrown(&prompts::too_many_calls(max)));
                }
                let query = input["query"].as_str().unwrap_or_default();
                let answer = (!searched.contains_key(&n)).then(|| search(query));
                let found = searched.get(&n).or(answer.as_ref()).cloned();
                let path = path.clone();
                shared.asked.push(Asked {
                    n,
                    path,
                    input,
                    answer,
                });
                Ok(HostValue::from(found.unwrap_or_default()))
            };
            return HostFunction::new_async(move |args, _| std::future::ready(call(&args))).into();
        }
        if !paths.contains(&path) {
            let named = format!("tools.{}", path.join("."));
            return Failure::missing(prompts::no_script_tool(&named)).into();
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
                    return Err(prompts::too_many_calls(max));
                }
                let (path, input) = (path.clone(), input.clone());
                shared.asked.push(Asked {
                    n,
                    path,
                    input,
                    answer: None,
                });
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

/// Adds the hash of each file in `value` to `found`, once.
fn hashes(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(file) if file.get("type").is_some_and(|it| it == "blob") => {
            let hash = file.get("hash").and_then(Value::as_str);
            let hash = hash.filter(|hash| !found.iter().any(|it| it == hash));
            found.extend(hash.map(str::to_owned));
        }
        Value::Object(fields) => fields.values().for_each(|value| hashes(value, found)),
        Value::Array(values) => values.iter().for_each(|value| hashes(value, found)),
        _ => {}
    }
}

/// What a script that ended with `outcome` says.
fn end(outcome: &Outcome, max_output: u64) -> End {
    let printed = outcome.log_lines();
    let cut = outcome.truncated.then_some(max_output);
    match outcome.json() {
        Ok(returned) => {
            let returned = match returned {
                Value::Null => None,
                Value::String(text) => Some(text),
                value => Some(value.to_string()),
            };
            End::Finished(prompts::script_ended(&printed, Ok(returned), cut))
        }
        Err(failed) => {
            let failed = Err(failed.message_lossy());
            End::Failed(prompts::script_ended(&printed, failed, cut))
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
