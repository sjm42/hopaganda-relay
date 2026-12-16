use super::*;
use serde_json::{Value, json};
use std::hash::{DefaultHasher, Hash, Hasher};

const ID: DeviceId = DeviceId([0, 17, 34, 51, 68, 85]);
const ADMIN: &str = "fictional-admin-token";
const EDIT: &str = "fictional-author-token";
const TOPIC: &str = "hopaganda/v1/relay/001122334455/set";
const A: &[u8] = br#"{"template_id":1,"template_revision":1,"values":{"text":"A"}}"#;
const B: &[u8] = br#"{"template_id":1,"template_revision":1,"values":{"text":"B"}}"#;

#[derive(Default)]
struct Memory {
    bytes: Vec<u8>,
    writes: usize,
    fail: bool,
}

impl Store for Memory {
    fn replace(&mut self, bytes: &[u8]) -> Result<()> {
        if self.fail {
            return Err(Error::Storage);
        }
        self.bytes = bytes.to_vec();
        self.writes += 1;
        Ok(())
    }
    // A deterministic test double for the device's PSA SHA-256 implementation.
    fn digest(&self, bytes: &[u8]) -> Result<[u8; 32]> {
        let mut h = DefaultHasher::new();
        bytes.hash(&mut h);
        let mut out = [0; 32];
        out[..8].copy_from_slice(&h.finish().to_le_bytes());
        Ok(out)
    }
}

fn boot(state: Option<&[u8]>) -> Relay<Memory> {
    Relay::open(ID, Memory::default(), state).unwrap()
}

fn call(r: &mut Relay<Memory>, method: &str, path: &str, body: &[u8], token: &str, ap: bool) -> Response {
    r.handle(Request {
        method,
        path: &format!("/api/v1/{path}"),
        body,
        token,
        maintenance_ap: ap,
        uptime: 42,
        utc: Some(1234),
        metrics: Value::Null,
    })
}
fn config(r: &mut Relay<Memory>, value: Value) -> Response {
    call(r, "PUT", "settings", value.to_string().as_bytes(), ADMIN, true)
}
fn setup(r: &mut Relay<Memory>) {
    let input = json!({"admin_token":ADMIN,"content_token":EDIT,"private_key":"dummy-secret",
        "profiles":[{"ssid":"fictional","password":"wifi-secret"}],"mqtt":{"uri":"mqtts://example.test","password":"mqtt-secret"}});
    assert_eq!(config(r, input).action, Action::Restart);
}

#[test]
fn three_formats_replay_after_rest_reboot_then_live_repeat() {
    let binary = wire::encode(&Message::Content(Content {
        target: Target::Relay(ID),
        revision: 100,
        issued_at: Some(70),
        operation: Operation::PlainText("A".into()),
    }))
    .unwrap();
    let mut r = boot(None);
    let inputs = [
        (TOPIC.to_owned(), binary.as_slice()),
        (format!("{TOPIC}/json"), A),
        (format!("{TOPIC}/text"), &b"A"[..]),
    ];
    for (topic, payload) in &inputs {
        r.mqtt(topic, payload, true, 2, None).unwrap();
    }
    assert_eq!(r.store.writes, 3);
    assert_eq!(r.state.revision, 1);
    assert_eq!(r.state.issued_at, None);
    assert_eq!(call(&mut r, "PUT", "content", B, "", false).status, 200);
    let mut r = boot(Some(&r.store.bytes));
    for (topic, payload) in &inputs {
        assert_eq!(r.mqtt(topic, payload, true, 3, None), Ok(Decision::Ignore));
    }
    assert_eq!(r.preview_text(), "B");
    assert_eq!(r.store.writes, 0);
    assert_eq!(r.mqtt(TOPIC, &binary, false, 4, Some(3000)), Ok(Decision::Replace));
    assert_eq!(r.mqtt(TOPIC, &binary, false, 5, Some(4000)), Ok(Decision::Unchanged));
    assert_eq!(r.state.issued_at, Some(3000));
    assert_eq!(r.store.writes, 1);
    assert_eq!(
        wire::decode(&r.acceptance().unwrap()).unwrap(),
        Message::Report(Report {
            relay: ID,
            target: Target::Relay(ID),
            revision: 3,
            result: ReportResult::Accepted
        })
    );
}

#[test]
fn failed_write_preserves_state_and_fingerprint() {
    let mut r = boot(None);
    let topic = format!("{TOPIC}/text");
    r.mqtt(&topic, b"A", false, 0, None).unwrap();
    r.store.fail = true;
    r.preview = false;
    r.report_pending = false;
    assert_eq!(r.mqtt(&topic, b"B", false, 1, None), Err(Error::Storage));
    assert_eq!(call(&mut r, "PUT", "content", B, "", false).status, 500);
    assert!(!r.preview && !r.report_pending);
    assert_eq!(r.preview_text(), "A");
    let mut restored = boot(Some(&r.store.bytes));
    assert_eq!(restored.mqtt(&topic, b"A", true, 3, None), Ok(Decision::Ignore));
    assert_eq!(restored.mqtt(&topic, b"B", true, 4, None), Ok(Decision::Replace));
}

#[test]
fn controls_size_and_fallback() {
    let mut r = boot(None);
    assert_eq!(config(&mut r, json!({"welcome":"Welcome"})).status, 200);
    assert_eq!(r.preview_text(), "Welcome");
    let size = call(&mut r, "POST", "content/size", A, "", false);
    assert_eq!(call(&mut r, "PUT", "content", A, "", false).status, 201);
    assert_eq!(
        serde_json::from_slice::<Value>(&size.body).unwrap()["bytes"],
        wire::encoded_len(&Message::Content(r.content(&r.state))).unwrap()
    );
    assert_eq!(call(&mut r, "POST", "content/blank", &[], "", false).status, 200);
    assert_eq!(r.preview_text(), "");
    assert_eq!(call(&mut r, "DELETE", "content", &[], "", false).status, 200);
    assert_eq!(r.preview_text(), "Welcome");
    assert_eq!(r.state.revision, 3);
    assert_eq!(boot(Some(&r.store.bytes)).state.revision, 3);
}

#[test]
fn invalid_inputs_never_change_flash() {
    let mut r = boot(None);
    let topic = format!("{TOPIC}/text");
    let wrong = wire::encode(&Message::Content(Content {
        target: Target::Display(ID),
        revision: 1,
        issued_at: None,
        operation: Operation::Blank,
    }))
    .unwrap();
    assert_eq!(r.mqtt(TOPIC, &wrong, false, 0, None), Err(Error::Target));
    assert_eq!(r.mqtt(&topic, &[], true, 0, None), Ok(Decision::Ignore));
    assert_eq!(r.mqtt(&topic, &[0xff], true, 0, None), Err(Error::Malformed));
    assert_eq!(r.mqtt(&topic, &[b'x'; 4096], false, 0, None), Err(Error::TooLarge));
    for invalid in [
        br#"{"values":{"text":"A"}}"#.as_slice(),
        br#"[1,1,["Hi"]]"#,
        b"{{{{{{{{{",
        br#"{"template_id":1,"template_revision":1,"values":{"text":"A","text":"B"}}"#,
    ] {
        assert_eq!(call(&mut r, "PUT", "content", invalid, "", false).status, 400);
    }
    assert_eq!(call(&mut r, "PUT", "content", &vec![0; 16385], "", false).status, 413);
    assert_eq!(r.store.writes, 0);
}

#[test]
fn same_device_backup_includes_keys_atomic_restore_and_corruption_detection() {
    let mut r = boot(None);
    setup(&mut r);
    r.mqtt(&format!("{TOPIC}/text"), b"visitor-secret", true, 1, None)
        .unwrap();
    let backup = call(&mut r, "POST", "backup", &[], ADMIN, false);
    assert_eq!(backup.status, 200);
    for secret in [
        "dummy-secret",
        "wifi-secret",
        "mqtt-secret",
        ADMIN,
        EDIT,
        "visitor-secret",
    ] {
        assert!(str::from_utf8(&backup.body).unwrap().contains(secret));
        for path in ["status", "settings", "events", "diagnostics"] {
            let reply = call(&mut r, "GET", path, &[], ADMIN, true);
            assert_eq!(reply.status, 200);
            assert!(!str::from_utf8(&reply.body).unwrap().contains(secret));
        }
    }
    let mut fresh = boot(None);
    config(&mut fresh, json!({"admin_token":ADMIN}));
    let before = fresh.store.bytes.clone();
    let mut bad: Value = serde_json::from_slice(&backup.body).unwrap();
    bad["state"]["settings"]["private_key"] = json!("tampered");
    assert_eq!(
        call(&mut fresh, "POST", "restore", bad.to_string().as_bytes(), ADMIN, false).status,
        409
    );
    fresh.store.fail = true;
    assert_eq!(
        call(&mut fresh, "POST", "restore", &backup.body, ADMIN, false).status,
        500
    );
    assert_eq!(fresh.store.bytes, before);
    fresh.store.fail = false;
    assert_eq!(
        call(&mut fresh, "POST", "restore", &backup.body, ADMIN, false).action,
        Action::Restart
    );
    assert_eq!(fresh.store.bytes, backup.body);
    assert_eq!(fresh.state.settings.private_key, "dummy-secret");
    assert!(Relay::open(DeviceId([1; 6]), Memory::default(), Some(&backup.body)).is_err());
    let mut future = fresh.state.clone();
    future.schema += 1;
    assert!(fresh.verify(&fresh.record(&future).unwrap()).is_err());
    assert!(fresh.verify(&backup.body[..backup.body.len() - 1]).is_err());
}

#[test]
fn replacement_restores_settings_and_content_under_the_new_identity() {
    const DESTINATION: DeviceId = DeviceId([1; 6]);
    const TEMP_ADMIN: &str = "temporary-admin-token";
    let mut source = boot(None);
    setup(&mut source);
    assert_eq!(
        config(
            &mut source,
            json!({"ntp":"ntp.example.test","mqtt":{"username":"original-relay"}})
        )
        .status,
        200
    );
    source
        .mqtt(&format!("{TOPIC}/text"), b"Saved message", true, 1, Some(1234))
        .unwrap();
    let backup = call(&mut source, "POST", "backup", &[], ADMIN, false);
    assert_eq!(
        call(&mut source, "POST", "restore/replacement", &backup.body, ADMIN, false).status,
        409
    );

    let mut dest = Relay::open(DESTINATION, Memory::default(), None).unwrap();
    assert_eq!(
        config(
            &mut dest,
            json!({"admin_token":TEMP_ADMIN,"private_key":"replacement-key"})
        )
        .status,
        200
    );
    let before = dest.store.bytes.clone();
    assert_eq!(
        call(&mut dest, "POST", "restore", &backup.body, TEMP_ADMIN, false).status,
        409
    );
    let mut tampered: Value = serde_json::from_slice(&backup.body).unwrap();
    tampered["state"]["settings"]["hostname"] = json!("tampered");
    assert_eq!(
        call(
            &mut dest,
            "POST",
            "restore/replacement",
            tampered.to_string().as_bytes(),
            TEMP_ADMIN,
            false
        )
        .status,
        409
    );
    dest.store.fail = true;
    assert_eq!(
        call(
            &mut dest,
            "POST",
            "restore/replacement",
            &backup.body,
            TEMP_ADMIN,
            false
        )
        .status,
        500
    );
    assert_eq!(dest.store.bytes, before);
    dest.store.fail = false;
    let restored = call(
        &mut dest,
        "POST",
        "restore/replacement",
        &backup.body,
        TEMP_ADMIN,
        false,
    );
    assert_eq!(restored.status, 200);
    assert_eq!(restored.action, Action::Restart);

    let mut reopened = Relay::open(DESTINATION, Memory::default(), Some(&dest.store.bytes)).unwrap();
    assert_eq!(reopened.state.device, DESTINATION.to_string());
    assert_eq!(reopened.state.settings.profiles[0].password, "wifi-secret");
    assert_eq!(reopened.state.settings.ntp, "ntp.example.test");
    assert_eq!(reopened.preview_text(), "Saved message");
    assert_eq!(reopened.state.revision, source.state.revision);
    assert_eq!(reopened.state.issued_at, source.state.issued_at);
    assert_eq!(reopened.state.settings.private_key, "replacement-key");
    assert!(reopened.state.sources.is_empty());
    assert!(reopened.state.settings.mqtt.uri.is_empty());
    assert!(reopened.state.settings.mqtt.username.is_empty());
    assert!(reopened.state.settings.mqtt.password.is_empty());
    assert_eq!(
        call(&mut reopened, "GET", "settings", &[], TEMP_ADMIN, false).status,
        403
    );
    assert_eq!(call(&mut reopened, "GET", "settings", &[], ADMIN, false).status, 200);
}

#[test]
fn privileges_and_local_control() {
    let mut r = boot(None);
    setup(&mut r);
    assert_eq!(call(&mut r, "GET", "status", &[], "", false).status, 200);
    assert_eq!(call(&mut r, "GET", "content", &[], "", false).status, 401);
    assert_eq!(call(&mut r, "PUT", "content", B, EDIT, false).status, 201);
    for path in ["ota", "self-test", "identify"] {
        assert_eq!(call(&mut r, "POST", path, &[], EDIT, true).status, 403);
    }
    let mut unconfigured = boot(None);
    for path in ["backup", "restore", "restore/replacement"] {
        assert_eq!(call(&mut r, "POST", path, &[], EDIT, true).status, 403);
        assert_eq!(call(&mut r, "POST", path, &[], EDIT, false).status, 403);
        assert_eq!(call(&mut r, "POST", path, &[], "", false).status, 401);
        assert_eq!(call(&mut unconfigured, "POST", path, &[], "", true).status, 403);
    }
    assert_eq!(call(&mut r, "POST", "backup", &[], ADMIN, true).status, 200);
    assert_eq!(call(&mut r, "GET", "settings", &[], EDIT, false).status, 403);
    assert_eq!(config(&mut r, json!({"content_enabled":false})).status, 200);
    assert_eq!(call(&mut r, "PUT", "content", A, EDIT, false).status, 403);
}

#[test]
fn settings_limits_and_secret_preservation() {
    let mut r = boot(None);
    setup(&mut r);
    let fixed = json!({"ssid":"demo","password":"test-test","address":"192.0.2.3","gateway":"192.0.2.1","mask":"255.255.255.0","dns":"192.0.2.2"});
    let enterprise = json!({"ssid":"lab","username":"person","password":"test","server_domain":"example.test","ca":"-----BEGIN CERTIFICATE-----"});
    assert_eq!(
        config(&mut r, json!({"profiles":[fixed,enterprise,{"ssid":"fictional"}]})).action,
        Action::Restart
    );
    assert_eq!(r.state.settings.profiles[2].password, "wifi-secret");
    for invalid in [
        json!({"profiles":[fixed,enterprise,{},{}]}),
        json!({"profiles":[{"ssid":"other"}]}),
        json!({"mqtt":{"uri":"mqtt://example.test"}}),
        json!({"profiles":[fixed,fixed]}),
    ] {
        assert_eq!(config(&mut r, invalid).status, 422);
    }
    assert_eq!(
        config(&mut r, json!({"mqtt":{"uri":"mqtts://other.test"}})).action,
        Action::Broker
    );
    assert!(r.state.settings.mqtt.password.is_empty());
}

#[test]
fn development_update_versions() {
    for v in ["0.1.0", "0.1.1", "0.10.0", "1.0.0"] {
        assert!(ota_allowed("0.1.0", v))
    }
    for v in ["0.0.99", "0.1", "0.1.0-alpha", "1.0.0.0", "-1.0.0"] {
        assert!(!ota_allowed("0.1.0", v))
    }
}

/// Optional cross-check against the host binary from the adjacent checkout.
#[test]
#[ignore = "set HOPG_CLI to a built hopg-cli and run with --ignored"]
fn cli_submissions_and_reports() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    fn cli(args: &[&str], input: &[u8]) -> Vec<u8> {
        let path = std::env::var_os("HOPG_CLI").expect("HOPG_CLI");
        let mut child = Command::new(path)
            .env_remove("HOPG_ROOT")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let result = child.wait_with_output().unwrap();
        assert!(result.status.success());
        result.stdout
    }
    let record=br#"{"version":1,"category":"content","target":{"relay":"001122334455"},"revision":1,"issued_at":null,"operation":"set","template_id":1,"template_revision":1,"values":{"text":"Hi"}}"#;
    let binary = cli(&["encode"], record);
    assert_eq!(cli(&["size"], record), b"17\n");
    assert_eq!(
        cli(&["encode", "--hex"], record),
        b"0100000011223344550100000101024869\n"
    );
    assert_eq!(cli(&["decode"], &binary).strip_suffix(b"\n").unwrap(), record);
    let mut relay = boot(None);
    for (i, (format, payload)) in [("postcard", binary.as_slice()), ("json", A), ("text", "Å".as_bytes())]
        .into_iter()
        .enumerate()
    {
        let line = String::from_utf8(cli(&["publish", "001122334455", format, "--dry-run"], payload)).unwrap();
        let (topic, hex) = line.trim().split_once('\t').unwrap();
        let input: Vec<_> = hex
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| u8::from_str_radix(str::from_utf8(p).unwrap(), 16).unwrap())
            .collect();
        assert_eq!(input, payload);
        assert_eq!(relay.mqtt(topic, &input, true, 1, None), Ok(Decision::Replace));
        let report: String = relay.acceptance().unwrap().iter().map(|b| format!("{b:02x}")).collect();
        let event = format!("hopaganda/v1/relay/001122334455/reported\t{report}\n");
        let output = String::from_utf8(cli(&["observe", "001122334455", "--stdin"], event.as_bytes())).unwrap();
        let response: Value = serde_json::from_str(output.split_once('\t').unwrap().1).unwrap();
        assert_eq!(response["result"], "Accepted");
        assert_eq!(response["revision"], i + 1);
    }
    assert_eq!(relay.preview_text(), "Å");
}

#[test]
fn preview_styles_do_not_change_source() {
    assert_eq!(
        oled_text("# Header\n**bold** and *italic*\n[accent]Å[/accent]\n\n## End"),
        "Header\nbold and italic\nÅ\n\nEnd"
    );
    assert_eq!(oled_text("[unknown] *open"), "[unknown] *open");
}

#[test]
fn rollback_reads_compatible_snapshot_without_rewriting() {
    let r = boot(None);
    let mut next = r.state.clone();
    next.firmware = "0.1.1".into();
    let data = r.record(&next).unwrap();
    let older = boot(Some(&data));
    assert_eq!(older.store.writes, 0);
    assert_eq!(older.state.firmware, "0.1.1");
}
