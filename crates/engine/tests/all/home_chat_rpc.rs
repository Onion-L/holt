//! Project-less chats work in a folder of their own
//! (ADR-home-space-for-project-less-chats, amended): `createChat` mints
//! `<data_dir>/workspace/<chatId>`, and the Turn runs there — never in the Home
//! space's shared folder, where every conversation used to pile its files. A
//! chat minted before the change keeps the folder its files already live in.

use crate::common;

use common::{Fixture, ScriptedProvider, ScriptedReply};
use holt_rpc::{RpcReply, RpcService, methods};
use serde_json::json;

/// The Home space's own folder — the shared ground of every pre-amendment chat.
fn home_path(fixture: &Fixture) -> String {
    fixture
        .data_dir
        .path()
        .join("workspace")
        .join("default")
        .display()
        .to_string()
}

fn chat_path(fixture: &Fixture, chat_id: &str) -> std::path::PathBuf {
    fixture.data_dir.path().join("workspace").join(chat_id)
}

/// One Turn whose scripted tool writes `name` into the run's working
/// directory — the physical proof of where the run executed.
fn write_script(name: &str) -> Vec<ScriptedReply> {
    vec![
        ScriptedReply::tool_call("w0", "write", json!({ "path": name, "content": "probe" })),
        ScriptedReply::text("done"),
    ]
}

async fn wait_drained(engine: &holt_engine::LocalEngine, chat_id: &str) {
    let RpcReply::Stream(mut watch) = engine
        .handle(methods::WATCH_MESSAGE_QUEUE, json!({ "chatId": chat_id }))
        .await
        .unwrap()
    else {
        panic!("queue watch");
    };
    loop {
        let frame = common::next_frame(&mut watch).await;
        if frame["pending"] == json!([]) && frame["activeMessageId"].is_null() {
            return;
        }
    }
}

async fn chat_row(engine: &holt_engine::LocalEngine, chat_id: &str) -> holt_proto::Chat {
    let RpcReply::Stream(mut chats) = engine
        .handle(methods::WATCH_CHATS, json!({}))
        .await
        .unwrap()
    else {
        panic!("chats watch");
    };
    let rows: Vec<holt_proto::Chat> =
        serde_json::from_value(common::next_frame(&mut chats).await).unwrap();
    rows.into_iter().find(|row| row.id == chat_id).unwrap()
}

#[tokio::test]
async fn a_project_less_chat_runs_in_its_own_folder() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(write_script("probe.txt"));
    let engine = fixture.engine(&provider);
    // createChat with no space: a "Work outside a project" chat.
    common::setup_ungated_chat(&engine, "chat-1").await;

    let own = chat_path(&fixture, "chat-1");
    assert!(own.is_dir(), "the chat's folder is created with the row");
    let row = chat_row(&engine, "chat-1").await;
    assert_eq!(row.space_id.as_deref(), Some(holt_proto::HOME_SPACE_ID));
    assert_eq!(row.cwd.as_deref(), Some(own.display().to_string().as_str()));

    // The composer only knows the space's path; admission resolves the folder.
    common::run_prompt(&engine, "chat-1", &home_path(&fixture), "write it").await;
    common::wait_for_requests(&provider, 2).await;
    wait_drained(&engine, "chat-1").await;

    assert_eq!(
        std::fs::read_to_string(own.join("probe.txt")).unwrap(),
        "probe"
    );
    assert!(
        !std::path::Path::new(&home_path(&fixture))
            .join("probe.txt")
            .exists(),
        "the Home space's shared folder stays untouched"
    );
    let row = chat_row(&engine, "chat-1").await;
    assert_eq!(row.cwd.as_deref(), Some(own.display().to_string().as_str()));
}

#[tokio::test]
async fn a_chat_minted_before_the_change_keeps_the_shared_folder() {
    let fixture = Fixture::new();
    let provider = ScriptedProvider::new(write_script("probe.txt"));
    let engine = fixture.engine(&provider);
    engine
        .handle(
            methods::SAVE_PROVIDER_KEY,
            json!({ "providerId": "openai", "key": "not-a-real-key" }),
        )
        .await
        .unwrap();
    // The shape an old build left behind: a Home chat whose cwd is the shared
    // folder. Its files stay where they are.
    engine
        .handle(
            methods::MUTATE,
            json!({
                "op": "createChat",
                "chatId": "legacy",
                "spaceId": holt_proto::HOME_SPACE_ID,
                "cwd": home_path(&fixture),
            }),
        )
        .await
        .unwrap();
    engine
        .handle(
            methods::MUTATE,
            json!({ "op": "setChatPermissionMode", "chatId": "legacy", "mode": "full-access" }),
        )
        .await
        .unwrap();

    common::run_prompt(&engine, "legacy", &home_path(&fixture), "write it").await;
    common::wait_for_requests(&provider, 2).await;
    wait_drained(&engine, "legacy").await;

    assert_eq!(
        std::fs::read_to_string(std::path::Path::new(&home_path(&fixture)).join("probe.txt"))
            .unwrap(),
        "probe"
    );
    assert!(!chat_path(&fixture, "legacy").join("probe.txt").exists());
    let row = chat_row(&engine, "legacy").await;
    assert_eq!(row.cwd.as_deref(), Some(home_path(&fixture).as_str()));
}
