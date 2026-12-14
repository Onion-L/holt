//! The workflow script host: one embedded QuickJS per run, on its own
//! thread. The script sees `agent()` / `parallel()` / `pipeline()` /
//! `log()` / `args` ([`PRELUDE`]); every `agent()` call is admitted against
//! the run's plan, then leaves the JS thread as an [`AgentRequest`] and
//! resolves with whatever the engine side replies. The host knows nothing
//! of chats or children — the caller owns what an agent request does.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use rquickjs::{
    AsyncContext, AsyncRuntime, CatchResultExt as _, Context, Function, Promise, Runtime,
    prelude::Async,
};
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::plan::PlanTracker;

const PRELUDE: &str = include_str!("prelude.js");
/// Runaway guard: a script loop can spawn without a model round in between,
/// so a run stops admitting agents past this many. Crossing it ends the run,
/// the way a plan refusal does — a catchable throw would let `parallel()`
/// keep going.
pub(crate) const MAX_AGENTS_PER_RUN: usize = 1000;
const MEMORY_LIMIT: usize = 256 * 1024 * 1024;

/// One `agent()` call's options as the script passed them (the prelude
/// fills `role` with `explorer`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(crate) struct AgentOptions {
    pub(crate) step: Option<String>,
    pub(crate) label: Option<String>,
    pub(crate) role: String,
    pub(crate) schema: Option<serde_json::Value>,
}

/// An `agent()` call leaving the script. The reply is the child's result —
/// its text, or its structured object — or `None` when the child failed or
/// was stopped (the script reads `null`).
pub(crate) struct AgentRequest {
    pub(crate) prompt: String,
    pub(crate) options: AgentOptions,
    pub(crate) reply: oneshot::Sender<Option<serde_json::Value>>,
}

/// The run's refusal: the plan's or the cap's refusal of an `agent()` call,
/// or the script reading an `args` key the call did not pass ([`PRELUDE`]).
/// The error, and a token that ends the run at once — even while the script
/// sits awaiting other agents.
#[derive(Clone, Default)]
struct Refusal {
    error: Arc<Mutex<Option<String>>>,
    token: CancellationToken,
}

impl Refusal {
    fn refuse(&self, error: String) {
        self.error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(error);
        self.token.cancel();
    }

    fn take(&self) -> String {
        self.error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .unwrap_or_else(|| "the plan refused an agent".into())
    }
}

pub(crate) enum ScriptEvent {
    Agent(AgentRequest),
    Log(String),
}

/// The script body wrapped so top-level `await` and `return` work and the
/// return value leaves as JSON (`undefined` reads as `null`).
fn wrap(script: &str) -> String {
    format!(
        "(async () => {{ const __holt_result = await (async () => {{\n{script}\n}})(); \
         return JSON.stringify(__holt_result === undefined ? null : __holt_result); }})()"
    )
}

/// Parse the script without running it, so a syntax error fails the
/// `Workflow` call itself instead of a run that never starts. Defining the
/// wrapper function compiles its body; nothing is called.
pub(crate) fn check_syntax(script: &str) -> Result<(), String> {
    let runtime = Runtime::new().map_err(|e| e.to_string())?;
    let context = Context::full(&runtime).map_err(|e| e.to_string())?;
    context.with(|ctx| {
        ctx.eval::<(), _>(format!("(async () => {{\n{script}\n}});"))
            .catch(&ctx)
            .map_err(|e| format!("script does not parse: {e}"))
    })
}

/// Run `script` on a dedicated thread. Agent calls and log lines arrive on
/// `events`; the returned receiver yields the script's return value, or the
/// error that ended it. Cancelling `cancel` interrupts the script (a busy
/// loop included) and ends the run with an error. An `agent()` the plan
/// refuses, one past [`MAX_AGENTS_PER_RUN`], and a read of an `args` key the
/// call did not pass end the run with that reason — `parallel()` cannot
/// turn it into a null, or a script drifting from its drawn graph, looping
/// past the cap, or prompting every child with `undefined` would carry on.
pub(crate) fn spawn(
    script: String,
    args: serde_json::Value,
    plan: Arc<Mutex<PlanTracker>>,
    events: mpsc::UnboundedSender<ScriptEvent>,
    cancel: CancellationToken,
) -> oneshot::Receiver<Result<serde_json::Value, String>> {
    let (done_tx, done_rx) = oneshot::channel();
    let refusal = Refusal::default();
    let spawned = std::thread::Builder::new()
        .name("holt-workflow".into())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(async {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err("workflow stopped".to_string()),
                        _ = refusal.token.cancelled() => Err(refusal.take()),
                        result = run(script, args, plan, events, cancel.clone(), refusal.clone()) => result,
                    }
                }),
                Err(error) => Err(error.to_string()),
            };
            let _ = done_tx.send(result);
        });
    if let Err(error) = spawned {
        let (tx, rx) = oneshot::channel();
        let _ = tx.send(Err(error.to_string()));
        return rx;
    }
    done_rx
}

async fn run(
    script: String,
    args: serde_json::Value,
    plan: Arc<Mutex<PlanTracker>>,
    events: mpsc::UnboundedSender<ScriptEvent>,
    cancel: CancellationToken,
    refusal: Refusal,
) -> Result<serde_json::Value, String> {
    let runtime = AsyncRuntime::new().map_err(|e| e.to_string())?;
    runtime.set_memory_limit(MEMORY_LIMIT).await;
    let interrupted = Arc::new(AtomicBool::new(false));
    {
        let interrupted = interrupted.clone();
        let refused = refusal.token.clone();
        let cancel = cancel.clone();
        runtime
            .set_interrupt_handler(Some(Box::new(move || {
                let stop = cancel.is_cancelled();
                if stop {
                    interrupted.store(true, Ordering::Release);
                }
                // A refusal must also break a busy loop the script entered
                // after its failed agent() call.
                stop || refused.is_cancelled()
            })))
            .await;
    }
    let context = AsyncContext::full(&runtime)
        .await
        .map_err(|e| e.to_string())?;
    let args = serde_json::to_string(&args).map_err(|e| e.to_string())?;
    let spawned = Arc::new(AtomicUsize::new(0));
    let output: Result<String, String> = context
        .async_with(async |ctx| {
            let globals = ctx.globals();
            let agent_events = events.clone();
            let agent_refusal = refusal.clone();
            let agent = Function::new(
                ctx.clone(),
                Async(move |prompt: String, options: String| {
                    let events = agent_events.clone();
                    let spawned = spawned.clone();
                    let plan = plan.clone();
                    let refusal = agent_refusal.clone();
                    async move {
                        if spawned.fetch_add(1, Ordering::AcqRel) >= MAX_AGENTS_PER_RUN {
                            let error =
                                format!("a run may start at most {MAX_AGENTS_PER_RUN} agents");
                            refusal.refuse(error.clone());
                            return Err(rquickjs::Error::new_from_js_message(
                                "agent", "result", error,
                            ));
                        }
                        let options: AgentOptions =
                            serde_json::from_str(&options).map_err(|e| {
                                rquickjs::Error::new_from_js_message(
                                    "options",
                                    "AgentOptions",
                                    e.to_string(),
                                )
                            })?;
                        let admitted = plan
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .admit(options.step.as_deref());
                        if let Err(error) = admitted {
                            refusal.refuse(error.clone());
                            return Err(rquickjs::Error::new_from_js_message(
                                "agent", "result", error,
                            ));
                        }
                        let (reply, answer) = oneshot::channel();
                        let sent = events.send(ScriptEvent::Agent(AgentRequest {
                            prompt,
                            options,
                            reply,
                        }));
                        // A host that went away (run stopped) answers as a
                        // failed child: the script reads null.
                        let value = match sent {
                            Ok(()) => answer.await.ok().flatten(),
                            Err(_) => None,
                        };
                        Ok::<_, rquickjs::Error>(
                            serde_json::to_string(&value).unwrap_or_else(|_| "null".into()),
                        )
                    }
                }),
            )
            .map_err(|e| e.to_string())?;
            let log_events = events.clone();
            let log = Function::new(ctx.clone(), move |text: String| {
                let _ = log_events.send(ScriptEvent::Log(text));
            })
            .map_err(|e| e.to_string())?;
            let args_refusal = refusal.clone();
            let refuse = Function::new(ctx.clone(), move |message: String| {
                args_refusal.refuse(message);
            })
            .map_err(|e| e.to_string())?;
            globals
                .set("__holt_agent", agent)
                .map_err(|e| e.to_string())?;
            globals.set("__holt_log", log).map_err(|e| e.to_string())?;
            globals
                .set("__holt_refuse", refuse)
                .map_err(|e| e.to_string())?;
            globals
                .set("__holt_args", args)
                .map_err(|e| e.to_string())?;
            ctx.eval::<(), _>(PRELUDE)
                .catch(&ctx)
                .map_err(|e| format!("workflow prelude failed: {e}"))?;
            let promise: Promise = ctx
                .eval(wrap(&script))
                .catch(&ctx)
                .map_err(|e| e.to_string())?;
            promise
                .into_future::<String>()
                .await
                .catch(&ctx)
                .map_err(|e| e.to_string())
        })
        .await;
    if interrupted.load(Ordering::Acquire) {
        return Err("workflow stopped".into());
    }
    if refusal.token.is_cancelled() {
        return Err(refusal.take());
    }
    let output = output?;
    serde_json::from_str(&output).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Drive a script against a fake host: `answer` maps a prompt to its
    /// reply (absent → the child failed). Returns the result, the requests
    /// in arrival order, and the log lines. Scripts name the one-step
    /// plan's `s` unless they run under [`drive_plan`].
    async fn drive(
        script: &str,
        args: serde_json::Value,
        answer: impl Fn(&str, &AgentOptions) -> Option<serde_json::Value> + Send + 'static,
    ) -> (
        Result<serde_json::Value, String>,
        Vec<(String, AgentOptions)>,
        Vec<String>,
    ) {
        let plan = serde_json::json!({"steps": [{"id": "s", "title": "S"}]});
        drive_plan(script, plan, args, answer).await
    }

    async fn drive_plan(
        script: &str,
        plan: serde_json::Value,
        args: serde_json::Value,
        answer: impl Fn(&str, &AgentOptions) -> Option<serde_json::Value> + Send + 'static,
    ) -> (
        Result<serde_json::Value, String>,
        Vec<(String, AgentOptions)>,
        Vec<String>,
    ) {
        let plan = serde_json::from_value(plan).unwrap();
        super::super::plan::validate(&plan).unwrap();
        let tracker = Arc::new(Mutex::new(PlanTracker::new(plan)));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let done = spawn(
            script.into(),
            args,
            tracker.clone(),
            tx,
            CancellationToken::new(),
        );
        let mut requests = Vec::new();
        let mut logs = Vec::new();
        while let Some(event) = rx.recv().await {
            match event {
                ScriptEvent::Agent(request) => {
                    let reply = answer(&request.prompt, &request.options);
                    tracker
                        .lock()
                        .unwrap()
                        .settle(request.options.step.as_deref().unwrap_or_default());
                    requests.push((request.prompt, request.options));
                    let _ = request.reply.send(reply);
                }
                ScriptEvent::Log(line) => logs.push(line),
            }
        }
        (done.await.unwrap(), requests, logs)
    }

    fn echo(prompt: &str, _: &AgentOptions) -> Option<serde_json::Value> {
        Some(serde_json::Value::String(format!("did {prompt}")))
    }

    #[tokio::test]
    async fn returns_the_script_value_as_json() {
        let (result, requests, _) = drive(
            "const a = await agent('one', { step: 's' }); return { a, n: args.n };",
            serde_json::json!({"n": 3}),
            echo,
        )
        .await;
        assert_eq!(result.unwrap(), serde_json::json!({"a": "did one", "n": 3}));
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1.role, "explorer");
    }

    #[tokio::test]
    async fn no_return_reads_as_null() {
        let (result, _, _) = drive(
            "await agent('x', { step: 's' });",
            serde_json::Value::Null,
            echo,
        )
        .await;
        assert_eq!(result.unwrap(), serde_json::Value::Null);
    }

    #[tokio::test]
    async fn parallel_starts_in_order_and_a_failure_is_null() {
        let (result, requests, logs) = drive(
            "return await parallel(['a', 'b', 'c'].map(x => () => agent(x, { step: 's' })));",
            serde_json::Value::Null,
            |prompt, _| (prompt != "b").then(|| serde_json::json!(prompt)),
        )
        .await;
        assert_eq!(result.unwrap(), serde_json::json!(["a", null, "c"]));
        let prompts: Vec<_> = requests.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(prompts, ["a", "b", "c"]);
        assert!(
            logs.is_empty(),
            "a null child is not an exception: {logs:?}"
        );
    }

    #[tokio::test]
    async fn a_throwing_parallel_step_is_logged_and_null() {
        let (result, _, logs) = drive(
            "return await parallel([() => agent('a', { step: 's' }), () => { throw new Error('boom'); }]);",
            serde_json::Value::Null,
            echo,
        )
        .await;
        assert_eq!(result.unwrap(), serde_json::json!(["did a", null]));
        assert_eq!(logs, ["step failed: boom"]);
    }

    #[tokio::test]
    async fn pipeline_items_do_not_wait_for_each_other() {
        // Item 0's first stage is held until item 1 reached its second
        // stage: a barrier between stages would deadlock this script.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let plan = serde_json::from_value(serde_json::json!({"steps": [
            {"id": "find", "title": "Find"},
            {"id": "check", "title": "Check", "after": ["find"]},
        ]}))
        .unwrap();
        let tracker = Arc::new(Mutex::new(PlanTracker::new(plan)));
        let done = spawn(
            "return await pipeline(['x', 'y'], (v) => agent('find ' + v, { step: 'find' }), \
             (v) => agent('check ' + v, { step: 'check' }));"
                .into(),
            serde_json::Value::Null,
            tracker.clone(),
            tx,
            CancellationToken::new(),
        );
        let mut held: Option<AgentRequest> = None;
        let mut seen = Vec::new();
        while let Some(event) = rx.recv().await {
            let ScriptEvent::Agent(request) = event else {
                continue;
            };
            seen.push(request.prompt.clone());
            if request.prompt == "find x" {
                held = Some(request);
                continue;
            }
            let reply = serde_json::json!(request.prompt.replace("find ", ""));
            tracker
                .lock()
                .unwrap()
                .settle(request.options.step.as_deref().unwrap());
            let _ = request.reply.send(Some(reply));
            if seen.contains(&"check y".to_string())
                && let Some(first) = held.take()
            {
                tracker.lock().unwrap().settle("find");
                let _ = first.reply.send(Some(serde_json::json!("x")));
            }
        }
        assert_eq!(
            done.await.unwrap().unwrap(),
            serde_json::json!(["check x", "check y"])
        );
        let check_y = seen.iter().position(|p| p == "check y").unwrap();
        let check_x = seen.iter().position(|p| p == "check x").unwrap();
        assert!(check_y < check_x, "item 1 ran ahead: {seen:?}");
    }

    #[tokio::test]
    async fn options_reach_the_host() {
        let (_, requests, _) = drive(
            "await agent('a', { step: 's', label: 'L', role: 'worker', schema: { type: 'object' } }); \
             await agent('b', { step: 's' });",
            serde_json::Value::Null,
            |_, _| Some(serde_json::json!({"ok": true})),
        )
        .await;
        let options: HashMap<_, _> = requests.into_iter().collect();
        assert_eq!(
            options["a"],
            AgentOptions {
                step: Some("s".into()),
                label: Some("L".into()),
                role: "worker".into(),
                schema: Some(serde_json::json!({"type": "object"})),
            }
        );
        assert_eq!(options["b"].role, "explorer");
    }

    #[tokio::test]
    async fn a_plan_refusal_fails_the_run_even_inside_parallel() {
        let plan = serde_json::json!({"steps": [
            {"id": "find", "title": "Find"},
            {"id": "check", "title": "Check", "after": ["find"]},
        ]});
        // `check` starts before any `find` agent finished: parallel() would
        // otherwise read the throw as a null and carry on. It goes first so
        // the refusal does not race this harness settling `find`.
        let (result, requests, _) = drive_plan(
            "const r = await parallel([() => agent('c', { step: 'check' }), () => agent('f', { step: 'find' })]); \
             return r;",
            plan.clone(),
            serde_json::Value::Null,
            echo,
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("before any \"find\""), "{error}");
        assert!(requests.iter().all(|(prompt, _)| prompt != "c"));
        for (script, expected) in [
            ("await agent('x');", "needs a step"),
            ("await agent('x', { step: 'draft' });", "not in the plan"),
            ("phase('Find');", "phase() is gone"),
        ] {
            let (result, _, _) =
                drive_plan(script, plan.clone(), serde_json::Value::Null, echo).await;
            let error = result.unwrap_err();
            assert!(error.contains(expected), "{script}: {error}");
        }
    }

    #[tokio::test]
    async fn unknown_agent_options_fail_the_run() {
        let (result, requests, _) = drive(
            "await agent('a', { output_schema: { type: 'object' } });",
            serde_json::Value::Null,
            echo,
        )
        .await;
        assert!(requests.is_empty());
        let error = result.unwrap_err();
        assert!(error.contains("no option \"output_schema\""), "{error}");
        assert!(error.contains("did you mean schema?"), "{error}");
    }

    #[tokio::test]
    async fn reading_an_args_key_the_call_did_not_pass_fails_the_run() {
        // A key read as `undefined` once reached every child's prompt and
        // the run finished as if it had worked: a worker wrote its file to
        // `undefined/undefined`.
        let (result, requests, _) = drive(
            "return await agent('Write to ' + args.projectRoot + '/' + args.fileName, { step: 's' });",
            serde_json::json!({"projectRoot": "/repo"}),
            echo,
        )
        .await;
        assert!(requests.is_empty(), "no child sees the word");
        let error = result.unwrap_err();
        assert!(
            error.contains("args.fileName is not set (this run's args has projectRoot)"),
            "{error}"
        );
        assert!(error.contains("\"fileName\" in args"), "{error}");

        let (result, _, _) = drive("return args.fileName;", serde_json::Value::Null, echo).await;
        let error = result.unwrap_err();
        assert!(
            error.contains("args.fileName is not set (this call passed no args)"),
            "{error}"
        );

        let (result, _, _) = drive("return args[2];", serde_json::json!(["a"]), echo).await;
        let error = result.unwrap_err();
        assert!(
            error.contains("args.2 is not set (this run's args has 0)"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_missing_args_key_fails_the_run_even_inside_parallel() {
        // parallel() nulls the throw; the refusal ends the run all the same.
        let (result, _, logs) = drive(
            "return await parallel([() => agent('a', { step: 's' }), () => agent(args.projectRoot, { step: 's' })]);",
            serde_json::Value::Null,
            echo,
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("args.projectRoot is not set"), "{error}");
        assert!(
            logs.iter()
                .any(|line| line.starts_with("step failed: args.projectRoot is not set")),
            "{logs:?}"
        );
    }

    #[tokio::test]
    async fn args_presence_checks_stay_plain() {
        // `in`, Object.keys, JSON.stringify's `toJSON` probe, and await's
        // `then` probe never read a key: only a bare property read does.
        let (result, _, logs) = drive(
            "const checked = !('fileName' in args) && Object.keys(args).length === 1 \
             && JSON.stringify(args) === '{\"projectRoot\":\"/repo\"}' \
             && args.hasOwnProperty('projectRoot'); \
             await Promise.resolve(args); \
             return [checked, args.projectRoot];",
            serde_json::json!({"projectRoot": "/repo"}),
            echo,
        )
        .await;
        assert_eq!(result.unwrap(), serde_json::json!([true, "/repo"]));
        assert!(logs.is_empty(), "{logs:?}");
    }

    #[tokio::test]
    async fn the_tool_description_example_runs() {
        let description = super::super::DESCRIPTION;
        let (_, example) = description.split_once("Example plan:\n").unwrap();
        let (plan, example) = example.split_once("\n\nExample script:\n").unwrap();
        let (script, _) = example.split_once("\n\nTo rerun").unwrap();
        let plan: serde_json::Value = serde_json::from_str(plan).unwrap();

        let (result, requests, _) = drive_plan(
            script,
            plan.clone(),
            serde_json::Value::Null,
            |_, options| {
                Some(match options.step.as_deref() {
                    Some("gather") => serde_json::json!({"versions": ["v1.2"]}),
                    Some("verify") => serde_json::json!("Confirmed v1.2"),
                    step => panic!("unexpected example step {step:?}"),
                })
            },
        )
        .await;
        assert_eq!(result.unwrap(), "Confirmed v1.2");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].1.step.as_deref(), Some("gather"));
        assert_eq!(requests[0].1.schema.as_ref().unwrap()["type"], "object");
        assert_eq!(requests[1].1.step.as_deref(), Some("verify"));
        assert!(requests[1].0.contains(r#"{"versions":["v1.2"]}"#));

        let (result, requests, _) =
            drive_plan(script, plan, serde_json::Value::Null, |_, _| None).await;
        assert!(result.unwrap().is_null());
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].1.step.as_deref(), Some("gather"));
    }

    #[tokio::test]
    async fn clocks_and_randomness_throw() {
        for script in ["Date.now()", "Math.random()", "new Date()"] {
            let (result, _, _) = drive(script, serde_json::Value::Null, echo).await;
            let error = result.unwrap_err();
            assert!(
                error.contains("unavailable in workflow scripts"),
                "{script}: {error}"
            );
        }
        let (result, _, _) = drive(
            "return new Date(0).toISOString();",
            serde_json::Value::Null,
            echo,
        )
        .await;
        assert_eq!(
            result.unwrap(),
            serde_json::json!("1970-01-01T00:00:00.000Z")
        );
    }

    #[tokio::test]
    async fn the_agent_cap_rejects_past_the_limit() {
        let (result, requests, _) = drive(
            &format!(
                "for (let i = 0; i < {MAX_AGENTS_PER_RUN}; i++) await agent('a' + i, {{ step: 's' }}); await agent('over', {{ step: 's' }});"
            ),
            serde_json::Value::Null,
            echo,
        )
        .await;
        assert_eq!(requests.len(), MAX_AGENTS_PER_RUN);
        assert!(result.unwrap_err().contains("at most 1000 agents"));
    }

    #[tokio::test]
    async fn the_agent_cap_fails_the_run_even_inside_parallel() {
        // parallel() catches the throw. A wide call is legal (4096 items) and
        // used to return nulls for the overflow and succeed.
        let (result, requests, _) = drive(
            &format!(
                "return await parallel(Array.from({{ length: {} }}, (_, i) => () => agent('a' + i, {{ step: 's' }})));",
                MAX_AGENTS_PER_RUN + 1
            ),
            serde_json::Value::Null,
            echo,
        )
        .await;
        let error = result.unwrap_err();
        assert!(error.contains("at most 1000 agents"), "{error}");
        assert_eq!(requests.len(), MAX_AGENTS_PER_RUN);
    }

    #[tokio::test]
    async fn a_loop_past_the_agent_cap_ends_the_run() {
        // `parallel` nulls the throw, so an unbounded loop never returns.
        // Cancel only if the cap fails to stop it, so a regression cannot
        // pin the test process.
        let (tx, mut rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let plan =
            serde_json::from_value(serde_json::json!({"steps": [{"id": "s", "title": "S"}]}))
                .unwrap();
        let done = spawn(
            "while (true) await parallel([() => agent('x', { step: 's' })]);".into(),
            serde_json::Value::Null,
            Arc::new(Mutex::new(PlanTracker::new(plan))),
            tx,
            cancel.clone(),
        );
        let collect = async {
            let mut requests = 0usize;
            while let Some(event) = rx.recv().await {
                let ScriptEvent::Agent(request) = event else {
                    continue;
                };
                requests += 1;
                let _ = request.reply.send(Some(serde_json::json!("ok")));
            }
            (done.await.unwrap(), requests)
        };
        let collected = tokio::time::timeout(std::time::Duration::from_secs(5), collect).await;
        if collected.is_err() {
            cancel.cancel();
        }
        let (result, requests) = collected.expect("looping past the agent cap must end the run");
        let error = result.unwrap_err();
        assert!(error.contains("at most 1000 agents"), "{error}");
        assert_eq!(requests, MAX_AGENTS_PER_RUN);
    }

    #[tokio::test]
    async fn oversized_fanouts_are_refused() {
        let (result, requests, _) = drive(
            "return await parallel(Array.from({ length: 4097 }, () => () => agent('x', { step: 's' })));",
            serde_json::Value::Null,
            echo,
        )
        .await;
        assert!(requests.is_empty());
        assert!(result.unwrap_err().contains("at most 4096 items"));
    }

    #[tokio::test]
    async fn imports_and_errors_fail_the_run() {
        let (result, _, _) = drive("await import('fs');", serde_json::Value::Null, echo).await;
        assert!(result.is_err());
        let (result, _, _) = drive("throw new Error('nope');", serde_json::Value::Null, echo).await;
        assert!(result.unwrap_err().contains("nope"));
    }

    #[test]
    fn syntax_errors_are_caught_before_running() {
        assert!(check_syntax("return await agent('x');").is_ok());
        assert!(
            check_syntax("const = ;")
                .unwrap_err()
                .contains("does not parse")
        );
        // Parsing never executes: a top-level throw is not a syntax error.
        assert!(check_syntax("throw new Error('later');").is_ok());
    }

    #[tokio::test]
    async fn cancelling_interrupts_a_busy_script() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let plan =
            serde_json::from_value(serde_json::json!({"steps": [{"id": "s", "title": "S"}]}))
                .unwrap();
        let done = spawn(
            "while (true) {}".into(),
            serde_json::Value::Null,
            Arc::new(Mutex::new(PlanTracker::new(plan))),
            tx,
            cancel.clone(),
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), done)
            .await
            .expect("interrupted promptly")
            .unwrap();
        assert_eq!(result.unwrap_err(), "workflow stopped");
    }
}
