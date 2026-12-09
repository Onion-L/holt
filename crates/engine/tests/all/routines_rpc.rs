//! Routines (ADR-routines-fire-in-process-and-coalesce-missed-fires) over the RPC surface: create, list, delete, pause,
//! the Routines watch, and Run now — the run Chat's shape (the Routine's name as
//! a user-owned title, its model and Permission mode, the run marker, the
//! prompt verbatim as the first message), and persistence across restart.

use crate::common;

use std::path::Path;

use chrono::{TimeZone, Utc};
use common::{
    Fixture, ScriptedProvider, ScriptedReply, next_frame, run_prompt, wait_for_requests,
    wait_for_session_status,
};
use holt_engine::{Clock, LocalEngine};
use holt_rpc::{RpcError, RpcReply, RpcService, methods};
use serde_json::{Value, json};

const PROMPT: &str = "Summarize yesterday's commits.";

fn clock() -> Clock {
    Clock::manual(Utc.with_ymd_and_hms(2026, 10, 7, 9, 0, 0).unwrap())
}

async fn setup(fixture: &Fixture, provider: &ScriptedProvider) -> LocalEngine {
    setup_at(fixture, provider, clock()).await
}

async fn setup_at(fixture: &Fixture, provider: &ScriptedProvider, clock: Clock) -> LocalEngine {
    let engine = fixture.engine_with_clock(provider, clock);
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createSpace",
                "spaceId": "space-1",
                "deviceId": engine.engine_info().device_id,
                "path": fixture.cwd(),
            }),
        )
        .await
        .unwrap();
    engine
}

fn create_params(extra: Value) -> Value {
    let mut params = json!({
        "name": "Daily digest",
        "spaceId": "space-1",
        "prompt": PROMPT,
        "cron": "0 9 * * *",
        "timeZone": "Asia/Shanghai",
        "config": {
            "provider": "openai",
            "model": "openai/gpt-5.4",
            "reasoning": null,
            "permissionMode": "auto-review",
        },
    });
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    params
}

async fn create(engine: &LocalEngine, extra: Value) -> Value {
    let RpcReply::Value(routine) = engine
        .handle(methods::CREATE_ROUTINE, create_params(extra))
        .await
        .unwrap()
    else {
        panic!("CreateRoutine did not reply a value");
    };
    routine
}

async fn list(engine: &LocalEngine) -> Vec<Value> {
    let RpcReply::Value(value) = engine
        .handle(methods::LIST_ROUTINES, json!({}))
        .await
        .unwrap()
    else {
        panic!("ListRoutines did not reply a value");
    };
    value.as_array().unwrap().clone()
}

async fn run_now(engine: &LocalEngine, routine_id: &str) -> String {
    let RpcReply::Value(value) = engine
        .handle(methods::RUN_ROUTINE_NOW, json!({ "routineId": routine_id }))
        .await
        .unwrap()
    else {
        panic!("RunRoutineNow did not reply a value");
    };
    value["chatId"].as_str().unwrap().to_string()
}

async fn chat_row(engine: &LocalEngine, chat_id: &str) -> Option<Value> {
    let RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchChats did not return a stream");
    };
    next_frame(&mut chats)
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == chat_id)
        .cloned()
}

fn provider() -> ScriptedProvider {
    ScriptedProvider::new(vec![]).with_chat_script(PROMPT, vec![ScriptedReply::text("Done.")])
}

#[tokio::test]
async fn create_list_and_delete() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let RpcReply::Stream(mut watch) = engine
        .handle(methods::WATCH_ROUTINES, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchRoutines did not return a stream");
    };
    assert_eq!(next_frame(&mut watch).await, json!([]));

    let routine = create(&engine, json!({})).await;
    assert_eq!(routine["name"], "Daily digest");
    assert_eq!(routine["timeZone"], "Asia/Shanghai");
    assert_eq!(routine["checkout"], "main-checkout");
    assert_eq!(routine["createdAt"], "2026-10-07T09:00:00Z");
    assert_eq!(routine["runs"], json!([]));
    let id = routine["id"].as_str().unwrap();

    let frame = next_frame(&mut watch).await;
    assert_eq!(frame[0]["id"], id);
    let listed = list(&engine).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["prompt"], PROMPT);
    assert_eq!(listed[0]["config"]["permissionMode"], "auto-review");

    engine
        .handle(methods::DELETE_ROUTINE, json!({ "routineId": id }))
        .await
        .unwrap();
    assert_eq!(next_frame(&mut watch).await, json!([]));
    assert!(list(&engine).await.is_empty());
}

#[tokio::test]
async fn create_defaults_the_time_zone_and_rejects_bad_params() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let mut params = create_params(json!({}));
    params.as_object_mut().unwrap().remove("timeZone");
    let RpcReply::Value(routine) = engine
        .handle(methods::CREATE_ROUTINE, params)
        .await
        .unwrap()
    else {
        panic!("CreateRoutine did not reply a value");
    };
    assert!(!routine["timeZone"].as_str().unwrap().is_empty());

    for extra in [
        json!({ "name": "  " }),
        json!({ "prompt": "" }),
        json!({ "spaceId": "missing" }),
        json!({ "cron": "61 * * * *" }),
        json!({ "cron": "every morning" }),
        json!({ "timeZone": "Mars/Olympus_Mons" }),
        // A one-time `at` inside a DST spring-forward gap: rejected, not
        // silently shifted (2026-03-08 02:30 does not exist in New York).
        json!({ "cron": "", "at": "2026-03-08T02:30:00", "timeZone": "America/New_York" }),
    ] {
        let error = engine
            .handle(methods::CREATE_ROUTINE, create_params(extra.clone()))
            .await
            .err()
            .unwrap_or_else(|| panic!("{extra} was accepted"));
        assert!(
            matches!(error, RpcError::BadParams(_)),
            "{extra}: {error:?}"
        );
    }
    assert_eq!(list(&engine).await.len(), 1);
}

#[tokio::test]
async fn run_now_starts_a_run_chat_and_records_the_run() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();

    let chat_id = run_now(&engine, id).await;
    wait_for_requests(&provider, 1).await;
    assert!(
        common::summarize(&provider.requests()[0].messages)
            .first()
            .is_some_and(|first| first.contains(PROMPT)),
        "the prompt is the run's first message verbatim"
    );

    let row = chat_row(&engine, &chat_id).await.expect("run chat listed");
    assert_eq!(row["title"], "Daily digest");
    assert_eq!(row["titleSource"], "userManual");
    assert_eq!(row["spaceId"], "space-1");
    assert_eq!(row["cwd"], fixture.cwd());
    assert_eq!(row["config"]["model"], "openai/gpt-5.4");
    assert_eq!(row["config"]["permissionMode"], "auto-review");
    assert_eq!(row["createdAt"], "2026-10-07T09:00:00Z");
    assert!(row.get("worktree").is_none());
    assert_eq!(
        row["routineRun"],
        json!({
            "routineId": id,
            "routineName": "Daily digest",
            "missedFires": 0,
            "manual": true,
        })
    );

    let listed = list(&engine).await;
    let run = &listed[0]["runs"][0];
    assert_eq!(run["chatId"], chat_id);
    assert_eq!(run["manual"], true);
    assert_eq!(run["firedAt"], "2026-10-07T09:00:00Z");
    // Run now is off schedule: the schedule's anchor does not move.
    assert!(listed[0].get("lastFiredAt").is_none_or(Value::is_null));
}

#[tokio::test]
async fn routines_and_run_chats_survive_restart_and_delete() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap().to_string();
    let chat_id = run_now(&engine, &id).await;
    wait_for_requests(&provider, 1).await;
    drop(engine);

    let engine = fixture.engine_with_clock(&provider, clock());
    let listed = list(&engine).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["runs"][0]["chatId"], chat_id);

    engine
        .handle(methods::DELETE_ROUTINE, json!({ "routineId": id }))
        .await
        .unwrap();
    let row = chat_row(&engine, &chat_id)
        .await
        .expect("run chats outlive their Routine");
    assert_eq!(row["routineRun"]["routineName"], "Daily digest");
    let error = engine
        .handle(methods::RUN_ROUTINE_NOW, json!({ "routineId": id }))
        .await
        .err()
        .expect("a deleted Routine cannot run");
    assert!(matches!(error, RpcError::BadParams(_)));
}

/// Wait for the Routine `id` on the Routines watch to satisfy `done`.
async fn wait_for_routine(engine: &LocalEngine, id: &str, done: impl Fn(&Value) -> bool) -> Value {
    let RpcReply::Stream(mut watch) = engine
        .handle(methods::WATCH_ROUTINES, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchRoutines did not return a stream");
    };
    loop {
        let frame = next_frame(&mut watch).await;
        if let Some(routine) = frame
            .as_array()
            .unwrap()
            .iter()
            .find(|routine| routine["id"] == id)
            && done(routine)
        {
            return routine.clone();
        }
    }
}

async fn chats(engine: &LocalEngine) -> Vec<Value> {
    let RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchChats did not return a stream");
    };
    next_frame(&mut chats).await.as_array().unwrap().clone()
}

#[tokio::test]
async fn a_scheduled_fire_starts_a_run_chat_and_records_last_fired_at() {
    let fixture = Fixture::new();
    let provider = provider();
    let clock = clock();
    let engine = setup_at(&fixture, &provider, clock.clone()).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();
    // 09:00 in Shanghai is 01:00 UTC.
    assert_eq!(list(&engine).await[0]["nextFireAt"], "2026-10-08T01:00:00Z");

    clock.set(Utc.with_ymd_and_hms(2026, 10, 8, 1, 0, 0).unwrap());
    let fired = wait_for_routine(&engine, id, |routine| {
        !routine["runs"].as_array().unwrap().is_empty()
    })
    .await;
    assert_eq!(fired["lastFiredAt"], "2026-10-08T01:00:00Z");
    assert_eq!(fired["nextFireAt"], "2026-10-09T01:00:00Z");
    let run = &fired["runs"][0];
    assert_eq!(run["manual"], false);
    assert_eq!(run["firedAt"], "2026-10-08T01:00:00Z");

    wait_for_requests(&provider, 1).await;
    let chat_id = run["chatId"].as_str().unwrap();
    let row = chat_row(&engine, chat_id).await.expect("run chat listed");
    assert_eq!(row["title"], "Daily digest");
    assert_eq!(row["routineRun"]["manual"], false);
    assert_eq!(row["routineRun"]["missedFires"], 0);
}

#[tokio::test]
async fn deleting_a_routine_cancels_its_planned_fire() {
    let fixture = Fixture::new();
    let provider = provider();
    let clock = clock();
    let engine = setup_at(&fixture, &provider, clock.clone()).await;
    let doomed = create(&engine, json!({})).await;
    let kept = create(
        &engine,
        json!({ "name": "Later", "cron": "30 1 * * *", "timeZone": "UTC" }),
    )
    .await;
    engine
        .handle(
            methods::DELETE_ROUTINE,
            json!({ "routineId": doomed["id"] }),
        )
        .await
        .unwrap();

    clock.set(Utc.with_ymd_and_hms(2026, 10, 8, 1, 30, 0).unwrap());
    let kept_id = kept["id"].as_str().unwrap();
    wait_for_routine(&engine, kept_id, |routine| {
        !routine["lastFiredAt"].is_null()
    })
    .await;
    let fired: Vec<_> = chats(&engine)
        .await
        .into_iter()
        .filter_map(|chat| chat["routineRun"]["routineId"].as_str().map(str::to_string))
        .collect();
    assert_eq!(fired, [kept_id]);
}

/// Create a Routine in New York at `start`, assert its next fire, fire it,
/// and return the fire after that.
async fn new_york_fires(start: chrono::DateTime<Utc>, cron: &str, first: &str) -> Value {
    let fixture = Fixture::new();
    let provider = provider();
    let clock = Clock::manual(start);
    let engine = setup_at(&fixture, &provider, clock.clone()).await;
    let routine = create(
        &engine,
        json!({ "cron": cron, "timeZone": "America/New_York" }),
    )
    .await;
    let id = routine["id"].as_str().unwrap();
    assert_eq!(list(&engine).await[0]["nextFireAt"], first);

    clock.set(first.parse().unwrap());
    let fired = wait_for_routine(&engine, id, |routine| !routine["lastFiredAt"].is_null()).await;
    assert_eq!(fired["lastFiredAt"], first);
    fired["nextFireAt"].clone()
}

#[tokio::test]
async fn a_local_time_skipped_by_spring_forward_fires_at_the_next_valid_time() {
    // 2026-03-08 02:30 does not exist in New York; it fires at 03:00 EDT.
    let next = new_york_fires(
        Utc.with_ymd_and_hms(2026, 3, 7, 12, 0, 0).unwrap(),
        "30 2 * * *",
        "2026-03-08T07:00:00Z",
    )
    .await;
    // The next day is back on 02:30 EDT.
    assert_eq!(next, "2026-03-09T06:30:00Z");
}

#[tokio::test]
async fn a_local_time_repeated_by_fall_back_fires_once() {
    // 2026-11-01 01:30 happens twice in New York; only the first (EDT) fires.
    let next = new_york_fires(
        Utc.with_ymd_and_hms(2026, 10, 31, 12, 0, 0).unwrap(),
        "30 1 * * *",
        "2026-11-01T05:30:00Z",
    )
    .await;
    assert_eq!(next, "2026-11-02T06:30:00Z");
}

fn first_run(routine: &Value) -> Option<&Value> {
    routine["runs"].as_array().and_then(|runs| runs.first())
}

#[tokio::test]
async fn the_first_turn_decides_the_outcome_and_follow_ups_leave_it() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();

    let chat_id = run_now(&engine, id).await;
    let settled = wait_for_routine(&engine, id, |routine| {
        first_run(routine).is_some_and(|run| run["outcome"] != "running")
    })
    .await;
    assert_eq!(first_run(&settled).unwrap()["outcome"], "succeeded");

    // The provider has no reply for this prompt: the follow-up Turn fails.
    run_prompt(&engine, &chat_id, &fixture.cwd(), "And today's?").await;
    wait_for_requests(&provider, 2).await;
    let RpcReply::Stream(mut sessions) = engine
        .handle(methods::WATCH_SESSIONS, json!({}))
        .await
        .unwrap()
    else {
        panic!("WatchSessions did not return a stream");
    };
    wait_for_session_status(&mut sessions, &chat_id, "errored").await;
    assert_eq!(
        first_run(&list(&engine).await[0]).unwrap()["outcome"],
        "succeeded"
    );
}

#[tokio::test]
async fn a_failed_first_turn_fails_the_run() {
    let fixture = Fixture::new();
    // No script for the prompt: the run's only Turn fails.
    let provider = ScriptedProvider::new(vec![]);
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();
    run_now(&engine, id).await;
    let settled = wait_for_routine(&engine, id, |routine| {
        first_run(routine).is_some_and(|run| run["outcome"] != "running")
    })
    .await;
    assert_eq!(first_run(&settled).unwrap()["outcome"], "failed");
}

#[tokio::test]
async fn runs_live_at_quit_are_interrupted_on_launch() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    drop(engine);

    // A record the previous launch left running or waiting.
    let path = fixture.data_dir.path().join("routines.json");
    let mut stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    stored[0]["runs"] = json!([
        { "firedAt": "2026-10-07T08:00:00Z", "outcome": "waiting", "chatId": "c2" },
        { "firedAt": "2026-10-07T07:00:00Z", "outcome": "running", "chatId": "c1" },
        { "firedAt": "2026-10-07T06:00:00Z", "outcome": "succeeded", "chatId": "c0" },
    ]);
    std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();

    let engine = fixture.engine_with_clock(&provider, clock());
    let listed = list(&engine).await;
    assert_eq!(listed[0]["id"], routine["id"]);
    let outcomes: Vec<_> = listed[0]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run["outcome"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(outcomes, ["interrupted", "interrupted", "succeeded"]);
    drop(engine);
    let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        stored[0]["runs"][1]["outcome"], "interrupted",
        "the fix is persisted"
    );
}

#[tokio::test]
async fn deleting_a_run_chat_keeps_its_record_unopenable() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();
    let chat_id = run_now(&engine, id).await;
    wait_for_routine(&engine, id, |routine| {
        first_run(routine).is_some_and(|run| run["outcome"] == "succeeded")
    })
    .await;

    engine
        .handle(
            methods::MUTATE,
            json!({ "op": "deleteChat", "chatId": chat_id }),
        )
        .await
        .unwrap();
    let run = first_run(&list(&engine).await[0]).unwrap().clone();
    assert!(run.get("chatId").is_none());
    assert_eq!(run["note"], "chat deleted");
    assert_eq!(run["outcome"], "succeeded");
}

async fn set_paused(engine: &LocalEngine, id: &str, paused: bool) {
    engine
        .handle(
            methods::SET_ROUTINE_PAUSED,
            json!({ "routineId": id, "paused": paused }),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn fires_while_a_run_is_live_are_skipped() {
    let fixture = Fixture::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(vec![])
        .with_chat_script(PROMPT, vec![ScriptedReply::gated(gate.clone(), "Done.")]);
    let clock = clock();
    let engine = setup_at(&fixture, &provider, clock.clone()).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();
    let chat_id = run_now(&engine, id).await;
    wait_for_requests(&provider, 1).await;

    // Run now while the run is live: skipped, no Chat.
    let RpcReply::Value(reply) = engine
        .handle(methods::RUN_ROUTINE_NOW, json!({ "routineId": id }))
        .await
        .unwrap()
    else {
        panic!("RunRoutineNow did not reply a value");
    };
    assert!(reply.get("chatId").is_none());

    // So is the scheduled fire.
    clock.set(Utc.with_ymd_and_hms(2026, 10, 8, 1, 0, 0).unwrap());
    let fired = wait_for_routine(&engine, id, |routine| {
        routine["runs"].as_array().unwrap().len() == 3
    })
    .await;
    let runs = fired["runs"].as_array().unwrap();
    for (run, manual) in runs[..2].iter().zip([false, true]) {
        assert_eq!(run["outcome"], "skipped");
        assert_eq!(run["manual"], manual);
        assert!(run.get("chatId").is_none());
    }
    assert_eq!(runs[2]["chatId"], chat_id);
    assert_eq!(runs[2]["outcome"], "running");
    let run_chats = chats(&engine)
        .await
        .into_iter()
        .filter(|chat| !chat["routineRun"].is_null())
        .count();
    assert_eq!(run_chats, 1);

    gate.notify_one();
    wait_for_routine(&engine, id, |routine| {
        routine["runs"][2]["outcome"] == "succeeded"
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_fires_start_one_run() {
    const FIRES: usize = 8;
    let fixture = Fixture::new();
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let provider = ScriptedProvider::new(vec![])
        .with_chat_script(PROMPT, vec![ScriptedReply::gated(gate.clone(), "Done.")]);
    let engine = std::sync::Arc::new(setup(&fixture, &provider).await);
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap().to_string();

    let fires: Vec<_> = (0..FIRES)
        .map(|_| {
            let (engine, id) = (engine.clone(), id.clone());
            tokio::spawn(async move {
                engine
                    .handle(methods::RUN_ROUTINE_NOW, json!({ "routineId": id }))
                    .await
            })
        })
        .collect();
    let mut started = 0;
    for fire in fires {
        if let RpcReply::Value(value) = fire.await.unwrap().unwrap()
            && value.get("chatId").is_some()
        {
            started += 1;
        }
    }
    assert_eq!(started, 1);
    let runs = list(&engine).await[0]["runs"].clone();
    let live = runs
        .as_array()
        .unwrap()
        .iter()
        .filter(|run| run["outcome"] != "skipped")
        .count();
    assert_eq!((live, runs.as_array().unwrap().len()), (1, FIRES));
    gate.notify_one();
}

#[tokio::test]
async fn a_paused_routine_does_not_fire_and_resume_does_not_make_up() {
    let fixture = Fixture::new();
    let provider = provider();
    let clock = clock();
    let engine = setup_at(&fixture, &provider, clock.clone()).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();

    set_paused(&engine, id, true).await;
    let paused = list(&engine).await.remove(0);
    assert_eq!(paused["paused"], "user");
    assert!(paused.get("nextFireAt").is_none());

    // The 01:00 UTC fire passes while paused.
    clock.set(Utc.with_ymd_and_hms(2026, 10, 8, 2, 0, 0).unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        list(&engine).await[0]["runs"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    set_paused(&engine, id, false).await;
    let resumed = list(&engine).await.remove(0);
    assert!(resumed.get("paused").is_none());
    assert_eq!(resumed["nextFireAt"], "2026-10-09T01:00:00Z");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        list(&engine).await[0]["runs"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    clock.set(Utc.with_ymd_and_hms(2026, 10, 9, 1, 0, 0).unwrap());
    let fired = wait_for_routine(&engine, id, |routine| {
        !routine["runs"].as_array().unwrap().is_empty()
    })
    .await;
    assert_eq!(fired["runs"].as_array().unwrap().len(), 1);
    assert_eq!(fired["runs"][0]["firedAt"], "2026-10-09T01:00:00Z");
}

#[tokio::test]
async fn run_now_still_fires_a_user_paused_routine() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();

    set_paused(&engine, id, true).await;
    let chat_id = run_now(&engine, id).await;

    let settled = wait_for_routine(&engine, id, |routine| {
        first_run(routine).is_some_and(|run| run["outcome"] != "running")
    })
    .await;
    let run = first_run(&settled).unwrap();
    assert_eq!(run["manual"], true);
    assert_eq!(run["outcome"], "succeeded");
    assert_eq!(run["chatId"], chat_id.as_str());
}

#[tokio::test]
async fn fires_missed_while_quit_coalesce_into_one_catch_up_run() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();
    drop(engine);

    // Quit across the 01:00 UTC fires of Oct 8, 9 and 10.
    let engine = fixture.engine_with_clock(
        &provider,
        Clock::manual(Utc.with_ymd_and_hms(2026, 10, 10, 2, 0, 0).unwrap()),
    );
    let fired = wait_for_routine(&engine, id, |routine| first_run(routine).is_some()).await;
    assert_eq!(fired["runs"].as_array().unwrap().len(), 1);
    assert_eq!(fired["lastFiredAt"], "2026-10-10T01:00:00Z");
    assert_eq!(fired["nextFireAt"], "2026-10-11T01:00:00Z");
    let run = first_run(&fired).unwrap();
    assert_eq!(run["missedFires"], 3);
    assert_eq!(run["manual"], false);
    let row = chat_row(&engine, run["chatId"].as_str().unwrap())
        .await
        .expect("catch-up chat listed");
    assert_eq!(row["routineRun"]["missedFires"], 3);
}

#[tokio::test]
async fn a_clock_jump_past_fires_coalesces_into_one_catch_up_run() {
    let fixture = Fixture::new();
    let provider = provider();
    let clock = clock();
    let engine = setup_at(&fixture, &provider, clock.clone()).await;
    let routine = create(&engine, json!({ "cron": "0 * * * *", "timeZone": "UTC" })).await;
    let id = routine["id"].as_str().unwrap();

    // The device sleeps through 10:00, 11:00 and 12:00.
    clock.set(Utc.with_ymd_and_hms(2026, 10, 7, 12, 30, 0).unwrap());
    let fired = wait_for_routine(&engine, id, |routine| first_run(routine).is_some()).await;
    assert_eq!(fired["runs"].as_array().unwrap().len(), 1);
    assert_eq!(first_run(&fired).unwrap()["missedFires"], 3);
    assert_eq!(fired["lastFiredAt"], "2026-10-07T12:00:00Z");
    assert_eq!(fired["nextFireAt"], "2026-10-07T13:00:00Z");
}

#[tokio::test]
async fn a_paused_routine_has_no_catch_up_run() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();
    set_paused(&engine, id, true).await;
    drop(engine);

    let engine = fixture.engine_with_clock(
        &provider,
        Clock::manual(Utc.with_ymd_and_hms(2026, 10, 10, 2, 0, 0).unwrap()),
    );
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let listed = list(&engine).await;
    assert!(listed[0]["runs"].as_array().unwrap().is_empty());
    assert!(chats(&engine).await.is_empty());
}

fn first_outcome(routine: &Value) -> &str {
    first_run(routine)
        .and_then(|run| run["outcome"].as_str())
        .unwrap_or("")
}

#[tokio::test]
async fn a_pending_approval_moves_the_run_to_waiting_and_back() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![]).with_chat_script(
        PROMPT,
        vec![
            ScriptedReply::tool_call("call-1", "bash", json!({ "command": "echo hi" })),
            ScriptedReply::text("Done."),
        ],
    );
    let engine = setup(&fixture, &provider).await;
    let routine = create(
        &engine,
        json!({ "config": {
            "provider": "openai",
            "model": "openai/gpt-5.4",
            "reasoning": null,
            "permissionMode": "confirm-changes",
        } }),
    )
    .await;
    let id = routine["id"].as_str().unwrap();
    let chat_id = run_now(&engine, id).await;

    let approval = common::wait_for_gate(&engine, &chat_id, "call-1", "pending").await;
    wait_for_routine(&engine, id, |routine| first_outcome(routine) == "waiting").await;

    common::resolve_approval(&engine, &approval, json!({ "kind": "allow" })).await;
    let settled = wait_for_routine(&engine, id, |routine| {
        !first_run(routine).unwrap()["outcome"]
            .as_str()
            .is_some_and(|outcome| outcome == "waiting" || outcome == "running")
    })
    .await;
    assert_eq!(first_outcome(&settled), "succeeded");
}

#[tokio::test]
async fn an_unanswered_question_leaves_the_run_waiting_until_answered() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(vec![])
        .with_chat_script(
            PROMPT,
            vec![
                ScriptedReply::tool_call(
                    "call-1",
                    "ask_user",
                    json!({ "questions": [
                        { "question": "Which branch?", "options": ["main", "dev"] }
                    ] }),
                ),
                ScriptedReply::text("Asked."),
            ],
        )
        .with_chat_script(
            "To your question \"Which branch?\": main",
            vec![ScriptedReply::text("Summarized main.")],
        );
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();
    let chat_id = run_now(&engine, id).await;

    wait_for_routine(&engine, id, |routine| first_outcome(routine) == "waiting").await;
    let snapshot = common::transcript_snapshot(&engine, &chat_id).await;
    let card_id = snapshot["reset"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|entry| entry["parts"].as_array().unwrap())
        .find(|part| part["questions"].is_array())
        .and_then(|part| part["id"].as_str())
        .unwrap()
        .to_string();

    engine
        .handle(
            methods::SETTLE_QUESTION,
            json!({ "chatId": chat_id, "cardId": card_id, "choices": ["main"] }),
        )
        .await
        .unwrap();
    let settled = wait_for_routine(&engine, id, |routine| {
        !first_run(routine).unwrap()["outcome"]
            .as_str()
            .is_some_and(|outcome| outcome == "waiting" || outcome == "running")
    })
    .await;
    assert_eq!(first_outcome(&settled), "succeeded");
    assert_eq!(provider.requests().len(), 3);
}

fn init_repo(dir: &Path) {
    let repo = common::init_repo(dir);
    let sig = git2::Signature::now("t", "t@t").unwrap();
    std::fs::write(dir.join("README.md"), "hello\n").unwrap();
    let mut index = repo.index().unwrap();
    index.add_path(Path::new("README.md")).unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, "initial", &tree, &[])
        .unwrap();
}

#[tokio::test]
async fn new_worktree_routines_run_in_a_session_worktree() {
    let fixture = Fixture::new();
    init_repo(fixture.project_dir.path());
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({ "checkout": "new-worktree" })).await;

    let chat_id = run_now(&engine, routine["id"].as_str().unwrap()).await;
    let row = chat_row(&engine, &chat_id).await.unwrap();
    assert_eq!(
        row["worktree"],
        json!({ "repoPath": fixture.cwd(), "base": "HEAD" })
    );
    wait_for_requests(&provider, 1).await;
    assert!(
        fixture
            .data_dir
            .path()
            .join("worktrees")
            .join(&chat_id)
            .exists()
    );
}

#[tokio::test]
async fn update_changes_future_runs_only() {
    const NEW_PROMPT: &str = "List open pull requests.";
    let fixture = Fixture::new();
    let provider = provider().with_chat_script(NEW_PROMPT, vec![ScriptedReply::text("Two open.")]);
    let engine = setup(&fixture, &provider).await;
    let routine = create(&engine, json!({})).await;
    let id = routine["id"].as_str().unwrap();
    let first_chat = run_now(&engine, id).await;
    wait_for_requests(&provider, 1).await;

    let mut params = create_params(json!({
        "routineId": id,
        "name": "PR sweep",
        "prompt": NEW_PROMPT,
        "cron": "30 18 * * *",
    }));
    params["config"]["permissionMode"] = json!("full-access");
    let RpcReply::Value(updated) = engine
        .handle(methods::UPDATE_ROUTINE, params)
        .await
        .unwrap()
    else {
        panic!("UpdateRoutine did not reply a value");
    };
    assert_eq!(updated["id"], id);
    assert_eq!(updated["prompt"], NEW_PROMPT);
    assert_eq!(updated["createdAt"], routine["createdAt"]);

    let listed = list(&engine).await.remove(0);
    assert_eq!(listed["name"], "PR sweep");
    assert_eq!(listed["runs"].as_array().unwrap().len(), 1);
    assert_eq!(listed["runs"][0]["chatId"], first_chat);
    // The new schedule plans from the edit: 18:30 Shanghai today.
    assert_eq!(listed["nextFireAt"], "2026-10-07T10:30:00Z");

    let second_chat = run_now(&engine, id).await;
    wait_for_requests(&provider, 2).await;
    assert!(
        common::summarize(&provider.requests()[1].messages)
            .first()
            .is_some_and(|first| first.contains(NEW_PROMPT)),
        "the next run uses the edited prompt"
    );
    let row = chat_row(&engine, &second_chat)
        .await
        .expect("run chat listed");
    assert_eq!(row["title"], "PR sweep");
    assert_eq!(row["config"]["permissionMode"], "full-access");
    let old = chat_row(&engine, &first_chat).await.expect("old run kept");
    assert_eq!(old["title"], "Daily digest");

    let error = engine
        .handle(
            methods::UPDATE_ROUTINE,
            create_params(json!({ "routineId": id, "cron": "not a cron" })),
        )
        .await
        .err()
        .expect("rejected");
    assert!(matches!(error, RpcError::BadParams(message) if message.starts_with("invalid cron")));
    assert_eq!(list(&engine).await[0]["cron"], "30 18 * * *");
}

#[tokio::test]
async fn preview_lists_the_next_three_fires() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    // Now is Wednesday 17:00 in Shanghai: today's 09:00 has passed.
    let RpcReply::Value(preview) = engine
        .handle(
            methods::PREVIEW_ROUTINE_SCHEDULE,
            json!({ "cron": "0 9 * * 1-5", "timeZone": "Asia/Shanghai" }),
        )
        .await
        .unwrap()
    else {
        panic!("PreviewRoutineSchedule did not reply a value");
    };
    assert_eq!(
        preview,
        json!({
            "timeZone": "Asia/Shanghai",
            "fires": [
                "2026-10-08T09:00:00+08:00",
                "2026-10-09T09:00:00+08:00",
                "2026-10-12T09:00:00+08:00",
            ],
        })
    );

    for (params, prefix) in [
        (json!({ "cron": "61 * * * *" }), "invalid cron"),
        (
            json!({ "cron": "0 9 * * *", "timeZone": "Mars/Base" }),
            "unknown time zone",
        ),
    ] {
        let error = engine
            .handle(methods::PREVIEW_ROUTINE_SCHEDULE, params)
            .await
            .err()
            .expect("rejected");
        assert!(matches!(error, RpcError::BadParams(message) if message.starts_with(prefix)));
    }
}

#[tokio::test]
async fn removing_its_space_pauses_a_routine_until_edited_to_another() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let id = create(&engine, json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    engine
        .handle(
            methods::MUTATE,
            json!({ "op": "deleteSpace", "spaceId": "space-1" }),
        )
        .await
        .unwrap();
    let routine = list(&engine).await.remove(0);
    assert_eq!(routine["paused"], "space-removed");
    assert!(routine["runs"].as_array().unwrap().is_empty());
    assert!(routine["nextFireAt"].is_null());

    let error = engine
        .handle(methods::RUN_ROUTINE_NOW, json!({ "routineId": id }))
        .await
        .err()
        .expect("Run now refused");
    assert!(matches!(error, RpcError::Failed(message) if message.contains("project was removed")));
    let error = engine
        .handle(
            methods::SET_ROUTINE_PAUSED,
            json!({ "routineId": id, "paused": false }),
        )
        .await
        .err()
        .expect("plain resume refused");
    assert!(matches!(error, RpcError::BadParams(_)));
    let routine = list(&engine).await.remove(0);
    assert_eq!(routine["paused"], "space-removed");
    assert!(
        routine["runs"].as_array().unwrap().is_empty(),
        "nothing recorded"
    );

    // Edited back onto an existing Space, it resumes from now.
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createSpace",
                "spaceId": "space-2",
                "deviceId": engine.engine_info().device_id,
                "path": fixture.cwd(),
            }),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::UPDATE_ROUTINE,
            create_params(json!({ "routineId": id, "spaceId": "space-2" })),
        )
        .await
        .unwrap();
    let routine = list(&engine).await.remove(0);
    assert!(routine["paused"].is_null());
    assert_eq!(routine["nextFireAt"], "2026-10-08T01:00:00Z");
    run_now(&engine, &id).await;
    wait_for_requests(&provider, 1).await;
}

#[tokio::test]
async fn an_unavailable_model_fails_the_run_and_keeps_the_routine_active() {
    let fixture = Fixture::new();
    let provider = provider();
    let engine = setup(&fixture, &provider).await;
    let mut params = create_params(json!({}));
    params["config"]["model"] = json!("openai/retired-model");
    let RpcReply::Value(routine) = engine
        .handle(methods::CREATE_ROUTINE, params)
        .await
        .unwrap()
    else {
        panic!("CreateRoutine did not reply a value");
    };
    let id = routine["id"].as_str().unwrap();
    let error = engine
        .handle(methods::RUN_ROUTINE_NOW, json!({ "routineId": id }))
        .await
        .err()
        .expect("the run fails");
    assert!(matches!(&error, RpcError::Failed(message) if message.contains("retired-model")));

    let routine = list(&engine).await.remove(0);
    assert!(routine["paused"].is_null(), "the Routine stays active");
    assert!(!routine["nextFireAt"].is_null());
    let run = &routine["runs"][0];
    assert_eq!(run["outcome"], "failed");
    assert!(run["note"].as_str().unwrap().contains("retired-model"));
    assert!(run["chatId"].is_null(), "no run Chat is created");
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn a_one_time_routine_fires_once_then_has_no_next_fire() {
    let fixture = Fixture::new();
    let provider = provider();
    let clock = clock();
    let engine = setup_at(&fixture, &provider, clock.clone()).await;
    // Now is 17:00 in Shanghai; 21:00 tonight is 13:00 UTC — previewed in
    // the schedule's own zone, not UTC.
    let RpcReply::Value(preview) = engine
        .handle(
            methods::PREVIEW_ROUTINE_SCHEDULE,
            json!({ "at": "2026-10-07T21:00:00", "timeZone": "Asia/Shanghai" }),
        )
        .await
        .unwrap()
    else {
        panic!("PreviewRoutineSchedule did not reply a value");
    };
    assert_eq!(preview["fires"], json!(["2026-10-07T21:00:00+08:00"]));
    for at in ["2026-10-07T16:00:00", "2026-10-07T17:00:00"] {
        let error = engine
            .handle(
                methods::CREATE_ROUTINE,
                create_params(json!({ "cron": "", "at": at })),
            )
            .await
            .err()
            .expect("a past time is rejected");
        assert!(matches!(error, RpcError::BadParams(message) if message == "that time has passed"));
    }

    let routine = create(&engine, json!({ "cron": "", "at": "2026-10-07T21:00:00" })).await;
    let id = routine["id"].as_str().unwrap();
    assert_eq!(list(&engine).await[0]["nextFireAt"], "2026-10-07T13:00:00Z");

    clock.set(Utc.with_ymd_and_hms(2026, 10, 7, 13, 0, 0).unwrap());
    let fired = wait_for_routine(&engine, id, |routine| {
        !routine["runs"].as_array().unwrap().is_empty()
    })
    .await;
    assert_eq!(fired["lastFiredAt"], "2026-10-07T13:00:00Z");
    assert!(fired["nextFireAt"].is_null());
    assert_eq!(fired["runs"][0]["missedFires"], 0);
}

/// Seeds `agent-instances.json` (one Antigravity instance, experimental
/// on) before engine assembly, the way Settings would have left it.
fn seed_instances(
    fixture: &Fixture,
    enabled: bool,
    model_cached: bool,
    binary_override: Option<&str>,
) {
    let models = if model_cached {
        json!([{
            "id": "gemini-x",
            "name": "Gemini X",
            "thinkingLevels": ["high"],
            "supportsImages": false,
        }])
    } else {
        json!([])
    };
    let mut record = json!({
        "id": "work",
        "kind": "antigravity",
        "name": "Work",
        "enabled": enabled,
        "auth": { "method": "oauth-personal" },
        "modelCache": { "models": models, "stale": false },
        "createdAt": 1,
        "updatedAt": 1,
    });
    if let Some(path) = binary_override {
        record["binaryPathOverride"] = json!(path);
    }
    let file = json!({
        "experimentalEnabled": true,
        "instances": { "work": record },
    });
    std::fs::write(
        fixture.data_dir.path().join("agent-instances.json"),
        serde_json::to_string(&file).unwrap(),
    )
    .unwrap();
}

fn external_create_params() -> Value {
    let mut params = create_params(json!({}));
    params["config"] = json!({
        "agent": { "kind": "antigravity", "instanceId": "work" },
        "model": "gemini-x",
        "reasoning": "high",
        "permissionMode": "confirm-changes",
    });
    params
}

async fn run_now_result(engine: &LocalEngine, routine_id: &str) -> Result<String, RpcError> {
    match engine
        .handle(methods::RUN_ROUTINE_NOW, json!({ "routineId": routine_id }))
        .await
    {
        Ok(RpcReply::Value(value)) => Ok(value["chatId"].as_str().unwrap().to_string()),
        Err(error) => Err(error),
        Ok(_) => panic!("RunRoutineNow did not reply a value"),
    }
}

#[tokio::test]
async fn an_antigravity_routine_without_a_catalog_fails_as_model_unavailable() {
    let fixture = Fixture::new();
    seed_instances(&fixture, true, false, None);
    let provider = ScriptedProvider::new(vec![]);
    let engine = setup(&fixture, &provider).await;

    let RpcReply::Value(routine) = engine
        .handle(methods::CREATE_ROUTINE, external_create_params())
        .await
        .unwrap()
    else {
        panic!("CreateRoutine did not reply a value");
    };
    // The target round-trips as external — never reinterpreted as Holt.
    assert_eq!(routine["config"]["agent"]["kind"], "antigravity");
    assert!(routine["config"].get("provider").is_none());

    let error = run_now_result(&engine, routine["id"].as_str().unwrap())
        .await
        .unwrap_err();
    let RpcError::Failed(message) = error else {
        panic!("expected a failed fire, got {error:?}");
    };
    assert!(message.contains("model_unavailable"), "{message}");

    let routines = list(&engine).await;
    let run = &routines[0]["runs"][0];
    assert_eq!(run["outcome"], "failed");
    assert!(
        run["note"].as_str().unwrap().contains("model_unavailable"),
        "run note records the refusal: {run}"
    );
    assert!(run["chatId"].is_null(), "no substitute chat is created");
}

#[tokio::test]
async fn a_disabled_antigravity_instance_fails_as_agent_unavailable() {
    let fixture = Fixture::new();
    seed_instances(&fixture, false, true, None);
    let provider = ScriptedProvider::new(vec![]);
    let engine = setup(&fixture, &provider).await;

    let RpcReply::Value(routine) = engine
        .handle(methods::CREATE_ROUTINE, external_create_params())
        .await
        .unwrap()
    else {
        panic!("CreateRoutine did not reply a value");
    };
    let error = run_now_result(&engine, routine["id"].as_str().unwrap())
        .await
        .unwrap_err();
    let RpcError::Failed(message) = error else {
        panic!("expected a failed fire, got {error:?}");
    };
    assert!(message.contains("agent_unavailable"), "{message}");
    assert!(message.contains("disabled"), "{message}");
}

#[tokio::test]
async fn an_unprobeable_runtime_fails_as_agent_unavailable() {
    let fixture = Fixture::new();
    seed_instances(&fixture, true, true, Some("/nonexistent/holt-test/agy"));
    let provider = ScriptedProvider::new(vec![]);
    let engine = setup(&fixture, &provider).await;

    let RpcReply::Value(routine) = engine
        .handle(methods::CREATE_ROUTINE, external_create_params())
        .await
        .unwrap()
    else {
        panic!("CreateRoutine did not reply a value");
    };
    let error = run_now_result(&engine, routine["id"].as_str().unwrap())
        .await
        .unwrap_err();
    let RpcError::Failed(message) = error else {
        panic!("expected a failed fire, got {error:?}");
    };
    assert!(message.contains("agent_unavailable"), "{message}");
}
