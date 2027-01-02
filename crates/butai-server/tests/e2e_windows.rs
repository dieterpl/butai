//! Native Windows smoke coverage: private IPC, HTTP, framed control and ConPTY.
#![cfg(windows)]
use butai_protocol::framing::{decode, encode, length_codec};
use butai_protocol::local::{LocalListener, LocalStream};
use butai_protocol::{AttachTarget, ClientMsg, Command, Encoding, ServerMsg, PROTOCOL_VERSION};
use butai_server::config::{AgentDef, Config};
use futures::{SinkExt, StreamExt};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn http(socket: &Path, method: &str, path: &str, body: serde_json::Value) -> (u16, String) {
    let body = body.to_string();
    let mut stream = LocalStream::connect(socket).await.unwrap();
    stream.write_all(format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), stream.read_to_end(&mut bytes))
        .await
        .unwrap()
        .unwrap();
    let response = String::from_utf8(bytes).unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    (headers.split_whitespace().nth(1).unwrap().parse().unwrap(), body.into())
}
async fn output_until(socket: &Path, pane: u64, needle: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let (status, body) = http(
            socket,
            "GET",
            &format!("/v1/workspaces/1/panes/{pane}/output"),
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let output: serde_json::Value = serde_json::from_str(&body).unwrap();
        let lines = output["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|line| line.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        if lines.contains(needle) {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "missing {needle}: {body}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_daemon_runs_commands_and_batch_agents_over_both_protocols() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("butai.sock");
    let store = tmp.path().join("session.json");
    std::fs::write(tmp.path().join("butai-cwd-marker.txt"), "PROJECT_DIRECTORY_OK\r\n").unwrap();
    // A space in the path catches CreateProcess/CRT quoting regressions.
    let agent = tmp.path().join("fake agent.cmd");
    std::fs::write(
        &agent,
        "@echo off\r\necho BATCH_AGENT_OK\r\necho ARG_%~1\r\nset /p reply=\r\necho REPLY_%reply%\r\nexit /b 3\r\n",
    )
    .unwrap();
    let listener = LocalListener::bind(&socket).unwrap();
    let mut config = Config::default();
    config.general.default_shell = Some("cmd.exe".into());
    config.agents.push(AgentDef {
        name: "fake".into(),
        command: agent.to_string_lossy().into_owned(),
        args: vec!["argument with spaces_日本語".into()],
        resume_args: vec![],
        fork_args: Vec::new(),
        env: Default::default(),
        waiting_pattern: None,
        busy_pattern: None,
    });
    let daemon = tokio::spawn(butai_server::daemon::serve(listener, config, Some(store.clone())));
    let (status, body) = http(
        &socket,
        "POST",
        "/v1/workspaces",
        serde_json::json!({"name":"windows", "path":tmp.path()}),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    // The workspace's initial shell must stay in the project even though the
    // daemon canonicalizes its directory to a Windows verbatim path.
    let (_, body) =
        http(&socket, "GET", "/v1/workspaces/1/processes", serde_json::Value::Null).await;
    let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
    let shell = rows[0]["pane"].as_u64().unwrap();
    let (status, body) = http(
        &socket,
        "POST",
        &format!("/v1/workspaces/1/panes/{shell}/input"),
        serde_json::json!({"paste":"type butai-cwd-marker.txt\r"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    output_until(&socket, shell, "PROJECT_DIRECTORY_OK").await;
    let (status, body) =
        http(&socket, "POST", "/v1/workspaces/1/agents", serde_json::json!({"type":"fake"})).await;
    assert_eq!(status, 200, "{body}");
    let (_, body) = http(&socket, "GET", "/v1/workspaces/1/agents", serde_json::Value::Null).await;
    let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
    let pane = rows[0]["pane"].as_u64().unwrap();
    output_until(&socket, pane, "BATCH_AGENT_OK").await;
    output_until(&socket, pane, "ARG_argument with spaces_日本語").await;
    let (status, body) = http(
        &socket,
        "POST",
        &format!("/v1/workspaces/1/panes/{pane}/input"),
        serde_json::json!({"paste":"hello\r"}),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    output_until(&socket, pane, "REPLY_hello").await;

    let (status, body) = http(&socket, "POST", "/v1/workspaces/1/processes", serde_json::json!({"name":"smoke", "command":r#"echo "MANAGED_PROCESS_OK_日本語" & ping -n 30 127.0.0.1 >nul"#})).await;
    assert_eq!(status, 200, "{body}");
    let (_, body) =
        http(&socket, "GET", "/v1/workspaces/1/processes", serde_json::Value::Null).await;
    let rows: serde_json::Value = serde_json::from_str(&body).unwrap();
    let process = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "smoke")
        .expect("managed smoke process")["pane"]
        .as_u64()
        .unwrap();
    output_until(&socket, process, "MANAGED_PROCESS_OK_日本語").await;

    // Framed control shares the endpoint with REST and starts with a zero byte.
    let mut control = tokio_util::codec::Framed::new(
        LocalStream::connect(&socket).await.unwrap(),
        length_codec(),
    );
    control
        .send(
            encode(
                &ClientMsg::Hello {
                    proto_version: PROTOCOL_VERSION,
                    encoding: Encoding::Json,
                    cols: 80,
                    rows: 24,
                    target: AttachTarget::Control,
                    cwd: tmp.path().into(),
                },
                Encoding::Json,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(10), control.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        decode::<ServerMsg>(&frame, Encoding::Json).unwrap(),
        ServerMsg::Hello { .. }
    ));
    control
        .send(encode(&ClientMsg::Command(Command::KillServer), Encoding::Json).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), daemon).await.unwrap().unwrap();
    let state = std::fs::read_to_string(store).unwrap();
    assert!(state.contains("windows"));
    assert!(LocalStream::connect(&socket).await.is_err());
}

/// A worktree is made, recognised as part of its project, and removed, with
/// paths as Windows and as Git for Windows write them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn windows_worktrees_are_made_recognised_and_removed() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("butai.sock");
    let repo = tmp.path().join("proj");
    std::fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let run = std::process::Command::new("git").args(args).current_dir(&repo).output().unwrap();
        assert!(run.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&run.stderr));
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "a"]);
    let listener = LocalListener::bind(&socket).unwrap();
    let daemon = tokio::spawn(butai_server::daemon::serve(listener, Config::default(), None));

    async fn until(
        socket: &Path,
        path: &str,
        what: &str,
        ok: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let (_, body) = http(socket, "GET", path, serde_json::Value::Null).await;
            let got: serde_json::Value = serde_json::from_str(&body).unwrap();
            if ok(&got) {
                return got;
            }
            assert!(tokio::time::Instant::now() < deadline, "no {what}: {body}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let open = |path: String| {
        let socket = socket.clone();
        async move {
            let body = serde_json::json!({ "path": path });
            let (status, body) = http(&socket, "POST", "/v1/workspaces", body).await;
            assert_eq!(status, 201, "{body}");
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_u64().unwrap()
        }
    };
    let main = open(repo.to_string_lossy().into_owned()).await;
    until(&socket, "/v1/workspaces", "checkout", |l| l[0]["checkout"]["is_main"] == true).await;

    let wt = tmp.path().join("proj-fix");
    let made = serde_json::json!({ "path": wt, "branch": "fix", "new_branch": true });
    let route = format!("/v1/workspaces/{main}/git/worktree");
    let (status, body) = http(&socket, "POST", &route, made).await;
    assert!(status == 200 || status == 202, "{status}: {body}");
    // On disk and not open: the project says so without anybody asking git.
    until(&socket, "/v1/workspaces", "closed worktree", |l| {
        l[0]["checkout"]["closed"][0]["branch"] == "fix"
    })
    .await;

    // Opened by the path git lists it under, which has `/` in it.
    let list = format!("/v1/workspaces/{main}/git/worktrees");
    let listed = until(&socket, &list, "worktree", |l| l[1]["branch"] == "fix").await;
    let path = listed[1]["path"].as_str().unwrap().to_string();
    let fix = open(path.clone()).await;
    let both = until(&socket, "/v1/workspaces", "second checkout", |l| {
        l[1]["checkout"]["branch"] == "fix"
    })
    .await;
    assert_eq!(both[0]["checkout"]["key"], both[1]["checkout"]["key"], "two projects: {both}");
    assert_eq!(both[0]["checkout"]["closed"], serde_json::json!([]), "{both}");
    until(&socket, &list, "open worktree", |l| l[1]["workspace"] == fix).await;

    let null = || serde_json::Value::Null;
    assert_eq!(http(&socket, "DELETE", &format!("/v1/workspaces/{fix}"), null()).await.0, 200);
    let gone = format!("{route}?path={}", path.replace(' ', "%20"));
    let (status, body) = http(&socket, "DELETE", &gone, null()).await;
    assert!(status == 200 || status == 202, "{status}: {body}");
    until(&socket, &list, "removal", |l| l.as_array().is_some_and(|l| l.len() == 1)).await;
    assert!(!wt.exists(), "its folder is still there");
    daemon.abort();
}
