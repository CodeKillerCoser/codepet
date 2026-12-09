#[path = "../../test_support/mux_stdio.rs"]
mod mux_stdio;
use serde_json::Value;
use std::process::{Command, Stdio};

#[test]
fn standalone_binary_negotiates_mux_by_default() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codepet-provider-opencode"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let frames = [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "provider.initialize",
            "params": {
                "hostClientId": "framing-host",
                "hostDeviceId": "framing-device",
                "hostVersion": "0.1.0",
                "protocol": {"version": codepet_provider_sdk::PROTOCOL_VERSION, "minVersion": codepet_provider_sdk::MIN_PROTOCOL_VERSION}
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "2",
            "method": "provider.describe",
            "params": {}
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "3",
            "method": "provider.shutdown",
            "params": {}
        }),
    ];
    let mut responses = Vec::new();
    let (mut stdin, mut stdout) = mux_stdio::connect(child.stdin.take().unwrap(), child.stdout.take().unwrap());
    for frame in frames {
        let expected_id = frame["id"].as_str().unwrap();
        write_frame(&mut stdin, &frame);
        responses.push(read_response(&mut stdout, expected_id));
    }
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());
    assert_eq!(responses.len(), 3);
    assert_eq!(responses[0]["id"], "1");
    assert_eq!(responses[0]["result"]["protocol"]["selectedVersion"], codepet_provider_sdk::PROTOCOL_VERSION);
    assert_eq!(responses[1]["result"]["plugin"]["pluginId"], "dev.codepet.opencode");
    assert_eq!(responses[2]["result"]["accepted"], true);
}

#[test]
fn turn_generation_is_unique_across_provider_processes() {
    let first = start_turn_resource_from_fresh_provider();
    let second = start_turn_resource_from_fresh_provider();
    assert_ne!(first, second);
}

fn start_turn_resource_from_fresh_provider() -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_codepet-provider-opencode"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (mut stdin, mut stdout) = mux_stdio::connect(child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let route = serde_json::json!({
        "deviceId": "generation-device",
        "providerPluginId": "dev.codepet.opencode",
        "providerInstanceId": "generation-opencode"
    });
    let mut resource = None;
    let mut capability_revision = Value::Null;
    for mut frame in [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "initialize",
            "method": "provider.initialize",
            "params": {
                "hostClientId": "generation-host",
                "hostDeviceId": "generation-device",
                "hostVersion": "0.1.0",
                "protocol": {"version": codepet_provider_sdk::PROTOCOL_VERSION, "minVersion": codepet_provider_sdk::MIN_PROTOCOL_VERSION}
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "create",
            "method": "instance.create",
            "params": {
                "route": route,
                "instanceKind": "opencode",
                "displayName": "Generation OpenCode",
                "settings": {
                    "serverExecutable": env!("CARGO_BIN_EXE_opencode-server-fixture"),
                    "serverVersion": "1.18.25",
                    "serverArgs": ["serve"]
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "start",
            "method": "instance.start",
            "params": {"route": route}
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "turn",
            "method": "turn.start",
            "params": {
                "conversation": {
                    "deviceId": "generation-device",
                    "providerPluginId": "dev.codepet.opencode",
                    "providerInstanceId": "generation-opencode",
                    "nativeResourceId": "ses_fixture"
                },
                "clientRequestId": "same-client-message",
                "capabilityRevision": null,
                "input": { "kind": "text", "text": "needs approval" },
                "selection": {}
            }
        }),
    ] {
        let expected_id = frame["id"].as_str().unwrap().to_string();
        if expected_id == "turn" { frame["params"]["capabilityRevision"] = capability_revision.clone(); }
        write_frame(&mut stdin, &frame);
        let mut response = read_response(&mut stdout, &expected_id);
        assert!(response.get("error").is_none(), "{response}");
        if expected_id == "start" {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while response["result"]["instance"]["status"] != "ready" {
                assert!(std::time::Instant::now() < deadline, "instance did not become ready: {response}");
                std::thread::sleep(std::time::Duration::from_millis(10));
                write_frame(&mut stdin, &frame);
                response = read_response(&mut stdout, &expected_id);
                assert!(response.get("error").is_none(), "{response}");
            }
        }
        if expected_id == "start" { capability_revision = response["result"]["instance"]["capabilities"]["revision"].clone(); }
        if expected_id == "turn" {
            resource = Some(
                response["result"]["turn"]["resource"]["nativeResourceId"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
    }
    let shutdown = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "shutdown",
        "method": "provider.shutdown",
        "params": {}
    });
    write_frame(&mut stdin, &shutdown);
    let response = read_response(&mut stdout, "shutdown");
    assert_eq!(response["result"]["accepted"], true);
    drop(stdin);
    let status = child.wait().unwrap();
    drop(stdout);
    assert!(status.success(), "provider exited with {status}");
    resource.unwrap()
}

fn write_frame(stdin: &mut mux_stdio::Writer, frame: &Value) {
    stdin.send(frame.clone());
}

fn read_response(stdout: &mut mux_stdio::Reader, id: &str) -> Value {
    loop {
        let response = stdout.recv().expect("Provider mux response or event");
        if response["id"] == id { return response; }
    }
}

#[cfg(unix)]
#[test]
fn malformed_host_frame_still_cleans_up_the_owned_server() {
    let directory = tempfile::tempdir().unwrap();
    let pid_file = directory.path().join("opencode.pid");
    let mut child = Command::new(env!("CARGO_BIN_EXE_codepet-provider-opencode"))
        .env("OPENCODE_FIXTURE_PID_FILE", &pid_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (mut stdin, stdout) = mux_stdio::connect(child.stdin.take().unwrap(), child.stdout.take().unwrap());
    let route = serde_json::json!({
        "deviceId": "framing-device",
        "providerPluginId": "dev.codepet.opencode",
        "providerInstanceId": "framing-opencode"
    });
    for frame in [
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "provider.initialize",
            "params": {
                "hostClientId": "framing-host",
                "hostDeviceId": "framing-device",
                "hostVersion": "0.1.0",
                "protocol": {"version": codepet_provider_sdk::PROTOCOL_VERSION, "minVersion": codepet_provider_sdk::MIN_PROTOCOL_VERSION}
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "2",
            "method": "instance.create",
            "params": {
                "route": route,
                "instanceKind": "opencode",
                "displayName": "Framing OpenCode",
                "settings": {
                    "serverExecutable": env!("CARGO_BIN_EXE_opencode-server-fixture"),
                    "serverVersion": "1.18.25",
                    "serverArgs": ["serve"]
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": "3",
            "method": "instance.start",
            "params": {"route": route}
        }),
    ] {
        let expected_id = frame["id"].clone();
        write_frame(&mut stdin, &frame);
        let response = loop {
            let response = stdout.recv().expect("Provider mux response or event");
            if response["id"] == expected_id {
                break response;
            }
        };
        assert!(response.get("error").is_none(), "{response}");
    }
    assert!(pid_file.exists());
    let server_pid = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse::<i32>()
        .unwrap();

    stdin.corrupt_transport(false);
    drop(stdin);
    drop(stdout);
    let status = child.wait().unwrap();
    assert!(!status.success());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while unsafe { libc::kill(server_pid, 0) } == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_ne!(unsafe { libc::kill(server_pid, 0) }, 0);
}
