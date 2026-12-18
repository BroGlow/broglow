//! FreeHand sends the event name and the session folder name on stdin.
#![cfg(unix)]
mod common;

use common::{command, read_state, session, state_path, temp_home};
use serde_json::{json, Value};
use std::fs;

fn tracked_id<'a>(state: &'a Value, id: &str) -> &'a str {
    let prefix = format!("freehand:{id}:");
    let mut keys = state["freehand"]
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| k.starts_with(&prefix));
    let key = keys.next().unwrap();
    assert!(keys.next().is_none());
    key
}

#[test]
fn interactive_history_stays_hidden_until_work_and_replies_pause() {
    let home = temp_home();
    let root = home.path().join("custom freehand");
    let dir = root.join("sessions/20261217-030000-abcdef");
    fs::create_dir_all(&dir).unwrap();
    let meta = dir.join("session.json");
    fs::write(&meta, r#"{"project":"/repo","interactive":true}"#).unwrap();
    let send = |event: &str| {
        command(&home)
            .env("FREEHAND_HOME", &root)
            .arg("freehand-hook")
            .write_stdin(
                json!({"event":event,"session":"20261217-030000-abcdef",
                "cwd":"/worktree","status":"replied","elapsed_s":1.5})
                .to_string(),
            )
            .assert()
            .success()
            .stdout("");
        read_state(&home)
    };
    let opened = send("on_session_start");
    let key = tracked_id(&opened, "20261217-030000-abcdef");
    assert!(session(&opened, key).is_null());
    assert_eq!(
        opened["freehand"][key]["dir"],
        dir.canonicalize().unwrap().to_str().unwrap()
    );
    fs::write(meta, r#"{"project":"/repo","title":"A new conversation"}"#).unwrap();
    let row = session(&send("post_turn"), key);
    assert_eq!(row["status"], "inactive");
    assert_eq!(row["project_path"], "/repo");
    assert_eq!(row["harness"], "freehand");
    assert_eq!(row["name"], "A new conversation");
    assert_eq!(row["terminal"]["owner_pid"], std::process::id());

    // Browsing a finished conversation must not bring it back as paused.
    let mut finished = read_state(&home);
    finished["sessions"][key]["status"] = json!("done");
    finished.as_object_mut().unwrap().remove("freehand");
    common::seed_state(&home, &finished);
    assert!(session(&send("on_session_start"), key).is_null());
}

#[test]
fn headless_runs_are_working_and_explicit_no_project_is_respected() {
    let home = temp_home();
    let dir = home.path().join(".freehand/sessions/one-shot");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("session.json"),
        r#"{"interactive":false,"project":null}"#,
    )
    .unwrap();
    command(&home)
        .env_remove("FREEHAND_HOME")
        .arg("freehand-hook")
        .write_stdin(r#"{"event":"on_session_start","session":"one-shot","cwd":"/workspace"}"#)
        .assert()
        .success();
    let initial = read_state(&home);
    let key = tracked_id(&initial, "one-shot");
    let row = session(&initial, key);
    assert_eq!(row["status"], "active");
    assert!(row["project_path"].is_null());
    assert_eq!(row["terminal"]["owner_pid"], std::process::id());

    // FreeHand keeps interactive=false even when reopening the saved run in
    // its interactive client. The previous process has already ended.
    fs::create_dir(dir.join(".state")).unwrap();
    fs::write(dir.join(".state/meta.json"), r#"{"status":"done"}"#).unwrap();
    common::seed_state(&home, &json!({"sessions":{}}));
    command(&home)
        .arg("freehand-hook")
        .write_stdin(r#"{"event":"on_session_start","session":"one-shot"}"#)
        .assert()
        .success();
    let reopened = read_state(&home);
    assert!(session(&reopened, key).is_null());
    assert!(reopened["freehand"][key]["parked"].is_object());
}

#[test]
fn browsing_a_hosted_session_does_not_claim_it_but_a_native_turn_does() {
    let home = temp_home();
    let dir = home.path().join(".freehand/sessions/acp");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("session.json"), r#"{"interactive":true}"#).unwrap();
    let send = |event: &str, hosted: bool| {
        let mut cmd = command(&home);
        if hosted {
            cmd.env("T3_ACP_MCP_NODE", "/example/t3")
                .env("T3CODE_THREAD_ID", "host");
        }
        cmd.arg("freehand-hook")
            .write_stdin(json!({"event": event, "session": "acp"}).to_string())
            .assert()
            .success();
        read_state(&home)
    };
    let opened = send("on_session_start", true);
    let key = tracked_id(&opened, "acp");
    assert_eq!(opened["freehand"][key]["parked"]["t3_hosted"], true);
    let paused = send("post_turn", true);
    assert_eq!(paused["sessions"][key]["t3_hosted"], true);
    assert_eq!(
        send("on_session_start", false)["sessions"][key],
        paused["sessions"][key]
    );
    assert_eq!(
        send("post_turn", false)["sessions"][key]["t3_hosted"],
        false
    );
}

#[test]
fn cli_switch_retires_the_previous_chat_but_leaves_server_chats_open() {
    let home = temp_home();
    let send = |id: &str, event: &str| {
        let dir = home.path().join(".freehand/sessions").join(id);
        fs::create_dir_all(dir.join(".state")).unwrap();
        if id == "web" {
            fs::write(dir.join(".state/workbench.json"), "{}").unwrap();
        }
        command(&home)
            .arg("freehand-hook")
            .write_stdin(json!({"event":event,"session":id}).to_string())
            .assert()
            .success();
    };
    send("web", "post_turn");
    let web = home.path().join(".freehand/sessions/web");
    fs::write(web.join(".state/meta.json"), "rewind").unwrap();
    send("first", "post_turn");
    // This CLI conversation had been used in the web UI in the past.
    let first = home.path().join(".freehand/sessions/first");
    let old_marker = fs::File::create(first.join(".state/workbench.json")).unwrap();
    old_marker.set_modified(std::time::UNIX_EPOCH).unwrap();
    fs::write(first.join("messages.json"), "new CLI prompt").unwrap();
    send("next", "on_session_start");
    let state = read_state(&home);
    assert!(session(&state, tracked_id(&state, "first")).is_null());
    assert_eq!(
        session(&state, tracked_id(&state, "web"))["status"],
        "inactive"
    );
    let next = tracked_id(&state, "next").to_owned();
    assert!(session(&state, &next).is_null());

    // Esc followed immediately by /new can precede the next idle refresh.
    let mut stale = state;
    stale["sessions"][&next] = stale["freehand"][&next]["parked"].take();
    stale["sessions"][&next]["status"] = json!("active");
    common::seed_state(&home, &stale);
    send("third", "on_session_start");
    assert!(session(&read_state(&home), &next).is_null());
}

#[test]
fn cli_switch_keeps_a_concurrent_writer_and_a_late_web_snapshot_visible() {
    let home = temp_home();
    let send = |id: &str, event: &str| {
        command(&home)
            .arg("freehand-hook")
            .write_stdin(json!({"event":event,"session":id}).to_string())
            .assert()
            .success();
    };
    let session_dir = |id: &str| {
        let path = home.path().join(".freehand/sessions").join(id);
        fs::create_dir_all(path.join(".state")).unwrap();
        fs::create_dir_all(path.join("log")).unwrap();
        path
    };
    let web = session_dir("web");
    fs::write(web.join("log/journal.jsonl"), "turn").unwrap();
    fs::write(web.join(".state/workbench.json"), "{}").unwrap();
    let messages = fs::File::create(web.join("messages.json")).unwrap();
    messages
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        .unwrap();
    send("web", "post_turn");
    let cli = session_dir("cli");
    send("cli", "post_turn");
    let lock = fs::File::create(cli.join(".state/session.lock")).unwrap();
    lock.lock().unwrap();
    fs::write(cli.join("log/journal.jsonl"), "other writer").unwrap();
    send("next", "on_session_start");
    let state = read_state(&home);
    assert!(session(&state, tracked_id(&state, "cli")).is_object());
    assert!(session(&state, tracked_id(&state, "web")).is_object());
}

#[test]
fn late_reply_cannot_mask_a_new_turn_already_holding_the_lock() {
    let home = temp_home();
    let dir = home.path().join(".freehand/sessions/shared");
    fs::create_dir_all(dir.join(".state")).unwrap();
    fs::create_dir_all(dir.join("log")).unwrap();
    let lock = fs::File::create(dir.join(".state/session.lock")).unwrap();
    lock.lock().unwrap();
    fs::write(dir.join("log/journal.jsonl"), "next turn").unwrap();
    command(&home)
        .arg("freehand-hook")
        .write_stdin(r#"{"session":"shared","event":"post_turn"}"#)
        .assert()
        .success();
    let state = read_state(&home);
    assert_eq!(
        session(&state, tracked_id(&state, "shared"))["status"],
        "active"
    );
}

#[test]
fn opening_a_copy_after_its_original_exits_keeps_the_completed_row() {
    let home = temp_home();
    let send = |profile: &str, event: &str| {
        let root = home.path().join(profile);
        let dir = root.join("sessions/shared");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("session.json"),
            json!({"title":profile}).to_string(),
        )
        .unwrap();
        command(&home)
            .env("FREEHAND_HOME", &root)
            .arg("freehand-hook")
            .write_stdin(json!({"event":event,"session":"shared"}).to_string())
            .assert()
            .success();
        read_state(&home)
    };
    // Reconciliation drops the exited owner's tracking data, retaining its row.
    let mut finished = send("original", "post_turn");
    let id = tracked_id(&finished, "shared").to_owned();
    finished["sessions"][&id]["status"] = json!("done");
    finished.as_object_mut().unwrap().remove("freehand");
    common::seed_state(&home, &finished);
    let opened = send("copy", "on_session_start");
    assert_eq!(opened["sessions"][&id], finished["sessions"][&id]);
    let replied = send("copy", "post_turn");
    assert_eq!(replied["sessions"][&id], finished["sessions"][&id]);
    assert_eq!(replied["sessions"].as_object().unwrap().len(), 2);
    let resumed = send("original", "post_turn");
    assert_eq!(resumed["sessions"][&id]["status"], "inactive");
    assert_eq!(resumed["sessions"].as_object().unwrap().len(), 2);
}

#[test]
fn copied_acp_ids_keep_separate_rows_and_profile_aliases_reuse_the_same_row() {
    let home = temp_home();
    let send = |profile: &str, title: &str| {
        let root = home.path().join(profile);
        let dir = root.join("sessions/saved.chat");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("session.json"), json!({"title":title}).to_string()).unwrap();
        for event in ["on_session_start", "post_turn"] {
            command(&home)
                .env("FREEHAND_HOME", &root)
                .arg("freehand-hook")
                .write_stdin(json!({"event":event, "session":"saved.chat"}).to_string())
                .assert()
                .success();
        }
        read_state(&home)
    };
    let first = send("one", "first");
    let original_id = tracked_id(&first, "saved.chat");
    let copied = send("two", "second");
    let copy_id = copied["sessions"]
        .as_object()
        .unwrap()
        .keys()
        .find(|key| key.starts_with("freehand:saved.chat:") && key.as_str() != original_id)
        .unwrap();
    std::os::unix::fs::symlink(home.path().join("two"), home.path().join("alias")).unwrap();
    send("alias", "second again");
    let state = send("one", "first again");
    assert_eq!(state["sessions"].as_object().unwrap().len(), 2);
    assert_eq!(state["freehand"].as_object().unwrap().len(), 2);
    assert_eq!(session(&state, original_id)["name"], "first again");
    assert_eq!(session(&state, copy_id)["name"], "second again");
}

#[test]
fn opening_history_after_an_exit_preserves_the_surviving_writers_journal_cursor() {
    let home = temp_home();
    let dir = home.path().join(".freehand/sessions/shared");
    fs::create_dir_all(dir.join("log")).unwrap();
    command(&home)
        .arg("freehand-hook")
        .write_stdin(r#"{"event":"post_turn","session":"shared"}"#)
        .assert()
        .success();
    let initial = read_state(&home);
    let key = tracked_id(&initial, "shared");
    let mut writer = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let state = json!({
        "sessions": { (key): {"harness":"freehand","status":"inactive","last_updated":"now","t3_hosted":true}},
        "freehand": { (key): {"dir":dir.canonicalize().unwrap(),"journal_size":0,
            "other_clients":[{"terminal":{"owner_pid":writer.id()},"t3_hosted":false}]}}
    });
    common::seed_state(&home, &state);
    fs::write(dir.join("log/journal.jsonl"), "started elsewhere").unwrap();
    command(&home)
        .arg("freehand-hook")
        .write_stdin(r#"{"event":"on_session_start","session":"shared"}"#)
        .assert()
        .success();
    let state = read_state(&home);
    writer.wait().unwrap();
    assert_eq!(state["freehand"][key]["journal_size"], 0);
    assert_eq!(
        state["freehand"][key]["other_clients"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn delayed_hosted_reply_cannot_reclaim_an_already_recorded_direct_turn() {
    let home = temp_home();
    let dir = home.path().join(".freehand/sessions/acp");
    fs::create_dir_all(dir.join(".state")).unwrap();
    fs::create_dir_all(dir.join("log")).unwrap();
    fs::write(dir.join(".state/meta.json"), "saved").unwrap();
    fs::write(dir.join("log/journal.jsonl"), "two turns").unwrap();
    let mut cli = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let send = |hosted| {
        let mut cmd = command(&home);
        if hosted {
            cmd.env("T3CODE_THREAD_ID", "host");
        }
        cmd.arg("freehand-hook")
            .write_stdin(r#"{"event":"post_turn","session":"acp"}"#)
            .assert()
            .success();
    };
    send(false);
    let mut state = read_state(&home);
    let key = tracked_id(&state, "acp").to_owned();
    state["sessions"][&key]["terminal"]["owner_pid"] = json!(cli.id());
    state["freehand"][&key]["other_clients"] =
        json!([{"terminal":{"owner_pid":std::process::id()},"t3_hosted":true}]);
    common::seed_state(&home, &state);
    fs::write(dir.join(".state/workbench.json"), "old reply").unwrap();
    send(true);
    let row = session(&read_state(&home), &key);
    cli.wait().unwrap();
    assert_eq!(row["t3_hosted"], false);
    assert_eq!(row["terminal"]["owner_pid"], cli.id());
}

#[test]
fn malformed_unknown_or_unsafe_events_do_nothing() {
    let home = temp_home();
    for input in [
        "{",
        r#"{"event":"post_turn"}"#,
        r#"{"event":"post_turn","session":"../other"}"#,
        r#"{"event":"post_turn","session":".."}"#,
        r#"{"event":"post_turn","session":".hidden"}"#,
        r#"{"event":"on_session_start","session":""}"#,
        r#"{"event":"pre_bash","session":"a","command":"anything"}"#,
    ] {
        command(&home)
            .arg("freehand-hook")
            .write_stdin(input)
            .assert()
            .success();
    }
    assert!(!state_path(&home).exists());
}
