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
    displays: Vec<u8>,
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
    fn replace_displays(&mut self, bytes: &[u8]) -> Result<()> {
        if self.fail {
            return Err(Error::Storage);
        }
        self.displays = bytes.to_vec();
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
    assert_eq!(shown(&r), "B");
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

/// The default as the displays get it: plain text, empty when blank, the welcome text when none is set.
fn shown(r: &Relay<Memory>) -> String {
    match &r.state.directive {
        Operation::PlainText(text) => text.to_string(),
        Operation::Blank => String::new(),
        Operation::RemoveOverride => r.welcome_text(),
        other => format!("{other:?}"),
    }
}

#[test]
fn failed_write_preserves_state_and_fingerprint() {
    let mut r = boot(None);
    let topic = format!("{TOPIC}/text");
    r.mqtt(&topic, b"A", false, 0, None).unwrap();
    r.store.fail = true;
    r.content_changed = false;
    r.report_pending = false;
    assert_eq!(r.mqtt(&topic, b"B", false, 1, None), Err(Error::Storage));
    assert_eq!(call(&mut r, "PUT", "content", B, "", false).status, 500);
    assert!(!r.content_changed && !r.report_pending);
    assert_eq!(shown(&r), "A");
    let mut restored = boot(Some(&r.store.bytes));
    assert_eq!(restored.mqtt(&topic, b"A", true, 3, None), Ok(Decision::Ignore));
    assert_eq!(restored.mqtt(&topic, b"B", true, 4, None), Ok(Decision::Replace));
}

#[test]
fn controls_size_and_fallback() {
    let mut r = boot(None);
    assert_eq!(config(&mut r, json!({"welcome":"Welcome"})).status, 200);
    assert_eq!(shown(&r), "Welcome");
    let size = call(&mut r, "POST", "content/size", A, "", false);
    assert_eq!(call(&mut r, "PUT", "content", A, "", false).status, 201);
    assert_eq!(
        serde_json::from_slice::<Value>(&size.body).unwrap()["bytes"],
        wire::encoded_len(&Message::Content(r.content(&r.state))).unwrap()
    );
    assert_eq!(call(&mut r, "POST", "content/blank", &[], "", false).status, 200);
    assert_eq!(shown(&r), "");
    assert_eq!(call(&mut r, "DELETE", "content", &[], "", false).status, 200);
    assert_eq!(shown(&r), "Welcome");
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
fn a_record_from_before_new_settings_fields_still_loads() {
    let r = boot(None);
    let record = String::from_utf8(r.record(&r.state).unwrap()).unwrap();
    let (state, _) = record
        .strip_prefix(r#"{"state":"#)
        .and_then(|rest| rest.rsplit_once(r#","sha256":"#))
        .unwrap();
    // As 0.2.0 firmware before display updates wrote it: without the two display firmware fields.
    let old = state.replace(r#","display_firmware_url":"","display_firmware_offer":false"#, "");
    assert_ne!(old, state);
    let digest = Memory::default().digest(old.as_bytes()).unwrap();
    let archive = format!(
        r#"{{"state":{old},"sha256":{}}}"#,
        serde_json::to_string(&digest).unwrap()
    );
    let reopened = Relay::open(ID, Memory::default(), Some(archive.as_bytes())).unwrap();
    assert!(reopened.state == r.state);
    // A changed byte in the stored state still fails its digest.
    let tampered = archive.replacen(r#""schema":1"#, r#""schema": 1"#, 1);
    assert_ne!(tampered, archive);
    assert!(Relay::open(ID, Memory::default(), Some(tampered.as_bytes())).is_err());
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
    assert_eq!(shown(&reopened), "Saved message");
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
    assert_eq!(shown(&relay), "Å");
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

mod display_link {
    use super::*;
    use hopaganda_proto::link::{
        self, Features, Hello, Reject, Request as LinkRequest, Response as LinkResponse, Start, Status,
    };

    const DISPLAY: DeviceId = DeviceId([0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f]);
    const PEER: Address = Address {
        bytes: [0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x61],
        random: false,
    };
    const OTHER: Address = Address {
        bytes: [0x02, 0, 0, 0, 0, 1],
        random: true,
    };

    fn hello(display: DeviceId, firmware: &str) -> Vec<u8> {
        built(display, firmware, None)
    }

    fn built(display: DeviceId, firmware: &str, build: Option<[u8; 32]>) -> Vec<u8> {
        link::encode_request(&LinkRequest::Hello(Hello {
            display,
            model: "E1002",
            firmware,
            build,
            width: 800,
            height: 480,
            format: 3,
            features: Features(Features::BATTERY | Features::BUTTONS),
            start: Start::Button,
            battery_mv: Some(3900),
            power: Some(link::Power::Charging),
            relay_rssi_dbm: Some(-64),
            stored: None,
            applied: None,
        }))
        .unwrap()
    }

    fn exchange(
        r: &mut Relay<Memory>,
        peer: Address,
        request: &[u8],
        uptime: u64,
    ) -> (LinkResponse<'static>, LinkOutcome) {
        let (bytes, outcome) = r.ble_exchange(peer, true, Some(-60), request, uptime, Some(5_000_000));
        // Tests keep each answer; chunks borrow their bytes.
        (
            link::decode_response(Box::leak(bytes.into_boxed_slice())).unwrap(),
            outcome,
        )
    }

    fn welcome(status: Status) -> LinkResponse<'static> {
        LinkResponse::Welcome {
            relay: ID,
            status,
            utc_ms: Some(5_000_000),
            utc_offset_min: None,
        }
    }

    fn enroll(r: &mut Relay<Memory>, peer: Address) {
        enroll_display(r, peer, DISPLAY);
    }

    fn enroll_display(r: &mut Relay<Memory>, peer: Address, display: DeviceId) {
        assert_eq!(
            call(r, "POST", "displays/enroll", br#"{"code":"012345"}"#, ADMIN, false).status,
            202
        );
        assert_eq!(r.enrolling(43), Some(12345));
        assert!(r.ble_peer_allowed(peer, 43));
        r.ble_paired(peer, true, 44);
        assert_eq!(
            exchange(r, peer, &hello(display, "0.1.0"), 45),
            (welcome(Status::Enrolled), LinkOutcome::Continue)
        );
    }

    fn admin() -> Relay<Memory> {
        let mut r = boot(None);
        setup(&mut r);
        r
    }

    #[test]
    fn enrollment_binds_one_display_and_survives_reboot() {
        let mut r = admin();
        // No window: an unknown peer is refused before it can pair.
        assert!(!r.ble_peer_allowed(PEER, 40));
        enroll(&mut r, PEER);
        // The window closed with the enrollment.
        assert_eq!(r.enrolling(46), None);
        assert!(!r.ble_peer_allowed(OTHER, 46));
        assert!(r.ble_peer_allowed(PEER, 46));
        assert!(r.bond_wanted(PEER) && !r.bond_wanted(OTHER));
        assert_eq!(
            exchange(&mut r, PEER, &hello(DISPLAY, "0.1.0"), 50).0,
            welcome(Status::Known)
        );

        let list: Value = serde_json::from_slice(&call(&mut r, "GET", "displays", b"", ADMIN, false).body).unwrap();
        assert_eq!(list["displays"][0]["id"], "0a1b2c3d4e5f");
        assert_eq!(list["displays"][0]["address"], "0a:1b:2c:3d:4e:61");
        assert_eq!(list["displays"][0]["seen"]["battery_mv"], 3900);
        assert_eq!(list["displays"][0]["seen"]["power"], "charging");
        assert_eq!(list["displays"][0]["seen"]["start"], "button");
        assert_eq!(list["displays"][0]["seen"]["rssi_dbm"], -60);
        assert_eq!(list["displays"][0]["seen"]["relay_rssi_dbm"], -64);
        assert_eq!(list["enrollment"], Value::Null);

        let mut rebooted = boot(None);
        rebooted.load_displays(Some(&r.store.displays));
        assert_eq!(rebooted.display_count(), 1);
        assert_eq!(
            exchange(&mut rebooted, PEER, &hello(DISPLAY, "0.1.1"), 1).0,
            welcome(Status::Known)
        );
        // A firmware change refreshes the stored capabilities.
        assert_ne!(rebooted.store.displays, r.store.displays);
    }

    #[test]
    fn local_time_displays_get_the_relay_offset() {
        let mut r = admin();
        enroll(&mut r, PEER);
        let local = |r: &mut Relay<Memory>, uptime| {
            let request = hello(DISPLAY, "1.0.0");
            let LinkRequest::Hello(mut greeting) = link::decode_request(&request).unwrap() else {
                unreachable!()
            };
            greeting.features = Features(greeting.features.0 | Features::LOCAL_TIME);
            let request = link::encode_request(&LinkRequest::Hello(greeting)).unwrap();
            match exchange(r, PEER, &request, uptime).0 {
                LinkResponse::Welcome { utc_offset_min, .. } => utc_offset_min,
                other => panic!("{other:?}"),
            }
        };
        // Without a time zone the relay is on UTC. Displays without the feature never get an offset.
        assert_eq!(local(&mut r, 50), Some(0));
        assert_eq!(config(&mut r, json!({"time_zone":"IST-5:30"})).status, 200);
        assert_eq!(local(&mut r, 51), Some(330));
        assert_eq!(
            exchange(&mut r, PEER, &hello(DISPLAY, "1.0.0"), 52).0,
            welcome(Status::Known)
        );
        // A malformed zone is refused and the saved one kept.
        assert_eq!(config(&mut r, json!({"time_zone":"Europe/Helsinki"})).status, 422);
        assert_eq!(local(&mut r, 53), Some(330));
    }

    #[test]
    fn strangers_and_impostors_are_refused() {
        let mut r = admin();
        // Bonded but never introduced in a window.
        assert_eq!(
            exchange(&mut r, OTHER, &hello(DISPLAY, "0.1.0"), 1).0,
            LinkResponse::Rejected(Reject::Unknown)
        );
        enroll(&mut r, PEER);
        // A known address speaking for another display.
        let other_display = DeviceId([1; 6]);
        assert_eq!(
            exchange(&mut r, PEER, &hello(other_display, "0.1.0"), 50).0,
            LinkResponse::Rejected(Reject::Unknown)
        );
        // An unencrypted link is refused whatever it says.
        let (bytes, _) = r.ble_exchange(PEER, false, None, &hello(DISPLAY, "0.1.0"), 51, None);
        assert_eq!(
            link::decode_response(&bytes),
            Ok(LinkResponse::Rejected(Reject::Unknown))
        );
        assert_eq!(
            exchange(&mut r, PEER, b"\x01\x07", 52).0,
            LinkResponse::Rejected(Reject::Malformed)
        );
        assert_eq!(
            exchange(&mut r, PEER, b"\x02\x00", 52).0,
            LinkResponse::Rejected(Reject::Unsupported)
        );
    }

    #[test]
    fn pairing_needs_the_window_and_stops_after_failures() {
        let mut r = admin();
        for code in ["12345", "1234567", "12a456", ""] {
            let body = json!({ "code": code }).to_string();
            assert_eq!(
                call(&mut r, "POST", "displays/enroll", body.as_bytes(), ADMIN, false).status,
                422
            );
        }
        assert_eq!(
            call(&mut r, "POST", "displays/enroll", br#"{"code":"999999"}"#, "", false).status,
            401
        );
        assert_eq!(
            call(&mut r, "POST", "displays/enroll", br#"{"code":"999999"}"#, ADMIN, false).status,
            202
        );
        for _ in 0..3 {
            r.ble_paired(OTHER, false, 50);
        }
        assert_eq!(r.enrolling(51), None);
        // A window also expires on its own.
        assert_eq!(
            call(&mut r, "POST", "displays/enroll", br#"{"code":"999999"}"#, ADMIN, false).status,
            202
        );
        assert!(r.enrolling(42 + ENROLL_WINDOW_S - 1).is_some());
        assert_eq!(r.enrolling(42 + ENROLL_WINDOW_S), None);
        // Pairing after the window closed does not admit the peer.
        r.ble_paired(OTHER, true, 42 + ENROLL_WINDOW_S + 1);
        assert_eq!(
            exchange(&mut r, OTHER, &hello(DISPLAY, "0.1.0"), 400).0,
            LinkResponse::Rejected(Reject::Unknown)
        );
        assert_eq!(
            call(&mut r, "POST", "displays/enroll", br#"{"code":"999999"}"#, ADMIN, false).status,
            202
        );
        assert_eq!(call(&mut r, "DELETE", "displays/enroll", b"", ADMIN, false).status, 200);
        assert_eq!(r.enrolling(43), None);
    }

    #[test]
    fn removal_tells_the_display_then_forgets_it() {
        let mut r = admin();
        enroll(&mut r, PEER);
        let removed = call(&mut r, "DELETE", "displays/0a1b2c3d4e5f", b"", ADMIN, false);
        assert_eq!(removed.status, 200);
        assert_eq!(r.display_count(), 1);
        assert_eq!(
            exchange(&mut r, PEER, &hello(DISPLAY, "0.1.0"), 60),
            (welcome(Status::Removed), LinkOutcome::ForgetOnDisconnect(PEER))
        );
        assert_eq!(r.display_count(), 0);
        assert!(!r.ble_peer_allowed(PEER, 61));
        assert_eq!(
            call(&mut r, "DELETE", "displays/0a1b2c3d4e5f", b"", ADMIN, false).status,
            404
        );

        // Forcing drops the record at once and queues the bond.
        enroll(&mut r, PEER);
        assert_eq!(
            call(&mut r, "POST", "displays/0a1b2c3d4e5f/forget", b"", ADMIN, false).status,
            200
        );
        assert_eq!(r.display_count(), 0);
        assert_eq!(r.take_forgotten(), vec![PEER]);
        assert!(r.take_forgotten().is_empty());
        assert_eq!(
            call(&mut r, "GET", "displays/0a1b2c3d4e5f/forget", b"", ADMIN, false).status,
            404
        );
    }

    #[test]
    fn a_reset_display_enrolls_again_under_a_new_bond() {
        let mut r = admin();
        enroll(&mut r, PEER);
        // Same address again: the association is replaced and its new bond kept.
        enroll(&mut r, PEER);
        assert_eq!(r.display_count(), 1);
        assert!(r.take_forgotten().is_empty());
        // A new address: the old bond goes.
        enroll(&mut r, OTHER);
        assert_eq!(r.display_count(), 1);
        assert_eq!(r.take_forgotten(), vec![PEER]);
        assert!(!r.ble_peer_allowed(PEER, 50));
        // Encryption restored from a bond outside a window is not a pairing.
        r.ble_paired(OTHER, true, 60);
        assert_eq!(
            exchange(&mut r, OTHER, &hello(DISPLAY, "0.1.0"), 61).0,
            welcome(Status::Known)
        );
    }

    #[test]
    fn unreadable_associations_lock_changes() {
        let mut r = admin();
        enroll(&mut r, PEER);
        let mut damaged = r.store.displays.clone();
        let last = damaged.len() - 3;
        damaged[last] ^= 1;
        let mut rebooted = boot(None);
        setup(&mut rebooted);
        rebooted.load_displays(Some(&damaged));
        assert_eq!(rebooted.display_count(), 0);
        let writes = rebooted.store.writes;
        assert_eq!(
            call(
                &mut rebooted,
                "POST",
                "displays/enroll",
                br#"{"code":"012345"}"#,
                ADMIN,
                false
            )
            .status,
            500
        );
        assert_eq!(rebooted.store.writes, writes);
        let list: Value =
            serde_json::from_slice(&call(&mut rebooted, "GET", "displays", b"", ADMIN, false).body).unwrap();
        assert_eq!(list["locked"], true);
    }

    #[test]
    fn failed_association_write_keeps_the_window_and_old_state() {
        let mut r = admin();
        assert_eq!(
            call(&mut r, "POST", "displays/enroll", br#"{"code":"012345"}"#, ADMIN, false).status,
            202
        );
        r.ble_paired(PEER, true, 44);
        r.store.fail = true;
        assert_eq!(
            exchange(&mut r, PEER, &hello(DISPLAY, "0.1.0"), 45).0,
            LinkResponse::Rejected(Reject::Busy)
        );
        assert_eq!(r.display_count(), 0);
        r.store.fail = false;
        assert_eq!(
            exchange(&mut r, PEER, &hello(DISPLAY, "0.1.0"), 46).0,
            welcome(Status::Enrolled)
        );
    }
    fn hello_holding(stored: Option<link::FrameState>) -> Vec<u8> {
        let request = hello(DISPLAY, "0.2.0");
        let LinkRequest::Hello(mut greeting) = link::decode_request(&request).unwrap() else {
            unreachable!()
        };
        greeting.stored = stored;
        link::encode_request(&LinkRequest::Hello(greeting)).unwrap()
    }

    fn render_now(r: &mut Relay<Memory>) {
        let (input, revision) = r.render_input();
        r.set_rendering(input.clone(), crate::render(&input, revision), 50);
        assert!(!r.needs_rendering());
    }

    fn request(r: &mut Relay<Memory>, request: LinkRequest<'_>) -> LinkResponse<'static> {
        exchange(r, PEER, &link::encode_request(&request).unwrap(), 60).0
    }

    #[test]
    fn display_firmware_is_offered_once_switched_on() {
        use hopaganda_proto::firmware::encode_header;
        let mut r = admin();
        enroll(&mut r, PEER);
        let mut package = encode_header("E1002", "hopaganda-display", "0.2.1", 70_000, &[9; 32], &[600, 30]).unwrap();
        package.extend((0..630).map(|i| i as u8));
        let url = "http://192.0.2.1/firmware-disp.hgfw";
        // Without a URL nothing is fetched, and offering is off by default.
        assert_eq!(r.display_firmware_wanted(), None);
        let body = format!(r#"{{"display_firmware_url":"{url}"}}"#);
        assert_eq!(
            call(&mut r, "PUT", "settings", body.as_bytes(), ADMIN, false).status,
            200
        );
        assert_eq!(r.display_firmware_wanted().as_deref(), Some(url));
        assert!(
            r.install_display_firmware(url.into(), vec![1, 2, 3], [0; 32], 60)
                .is_err()
        );
        assert!(r.display_firmware_wanted().is_some());
        r.install_display_firmware(url.into(), package.clone(), [7; 32], 60)
            .unwrap();
        assert_eq!(r.display_firmware_wanted(), None);
        assert_eq!(request(&mut r, LinkRequest::Firmware), LinkResponse::Current);
        let on = br#"{"display_firmware_offer":true}"#;
        assert_eq!(call(&mut r, "PUT", "settings", on, ADMIN, false).status, 200);
        let LinkResponse::Firmware(offer) = request(&mut r, LinkRequest::Firmware) else {
            panic!("no firmware offer")
        };
        assert_eq!(
            (offer.version, offer.bytes, offer.digest),
            ("0.2.1", package.len() as u32, [7; 32])
        );
        let stale = LinkRequest::FirmwareFetch {
            digest: [8; 32],
            offset: 0,
        };
        assert_eq!(request(&mut r, stale), LinkResponse::Rejected(Reject::Stale));
        let mut fetched = Vec::new();
        while fetched.len() < package.len() {
            let fetch = LinkRequest::FirmwareFetch {
                digest: [7; 32],
                offset: fetched.len() as u32,
            };
            let LinkResponse::Chunk { data, .. } = request(&mut r, fetch) else {
                panic!("no chunk")
            };
            fetched.extend_from_slice(data);
        }
        assert_eq!(fetched, package);
        let listed = call(&mut r, "GET", "displays", b"", ADMIN, false);
        let listed: serde_json::Value = serde_json::from_slice(&listed.body).unwrap();
        assert_eq!(listed["firmware"]["package"]["version"], "0.2.1");
        let update = &listed["displays"][0]["update"];
        assert_eq!(
            (update["done"].as_u64(), update["installed"].as_bool()),
            (Some(package.len() as u64), Some(false))
        );
        // The display returns running the new version: done, and nothing more to offer.
        assert_eq!(
            exchange(&mut r, PEER, &hello(DISPLAY, "0.2.1"), 70).0,
            welcome(Status::Known)
        );
        let listed = call(&mut r, "GET", "displays", b"", ADMIN, false);
        let listed: serde_json::Value = serde_json::from_slice(&listed.body).unwrap();
        assert_eq!(listed["displays"][0]["update"]["installed"], true);
        assert_eq!(request(&mut r, LinkRequest::Firmware), LinkResponse::Current);
        // A display already past the package's version is not offered a downgrade.
        assert_eq!(
            exchange(&mut r, PEER, &hello(DISPLAY, "0.3.0"), 80).0,
            welcome(Status::Known)
        );
        assert_eq!(request(&mut r, LinkRequest::Firmware), LinkResponse::Current);
        // A new URL drops the package until it is fetched again.
        let body = br#"{"display_firmware_url":"http://192.0.2.1/other.hgfw"}"#;
        assert_eq!(call(&mut r, "PUT", "settings", body, ADMIN, false).status, 200);
        assert!(r.display_firmware_refetch());
        let bad = br#"{"display_firmware_url":"ftp://192.0.2.1/x"}"#;
        assert_ne!(call(&mut r, "PUT", "settings", bad, ADMIN, false).status, 200);
    }

    /// A 0.2.1 package for a 70,000-byte image whose application descriptor carries build 32 × 5a. Pseudo-random
    /// bytes after the descriptor keep the package many chunks long.
    fn package_0_2_1() -> Vec<u8> {
        use hopaganda_proto::firmware::{BLOCK_BYTES, encode_header};
        let mut state = 0x2545_f491u32;
        let mut image: Vec<u8> = (0..70_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        image[..208].fill(0);
        image[0] = 0xe9;
        image[32..36].copy_from_slice(&0xabcd_5432u32.to_le_bytes());
        image[176..208].fill(0x5a);
        let blocks: Vec<Vec<u8>> = image
            .chunks(BLOCK_BYTES as usize)
            .map(|b| miniz_oxide::deflate::compress_to_vec_zlib(b, 6))
            .collect();
        let lengths: Vec<u32> = blocks.iter().map(|b| b.len() as u32).collect();
        let mut package = encode_header("E1002", "hopaganda-display", "0.2.1", 70_000, &[9; 32], &lengths).unwrap();
        package.extend(blocks.concat());
        package
    }

    #[test]
    fn one_display_downloads_firmware_at_a_time() {
        const SECOND: DeviceId = DeviceId([0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x60]);
        const SECOND_PEER: Address = Address {
            bytes: [0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x62],
            random: false,
        };
        let mut r = admin();
        enroll(&mut r, PEER);
        enroll_display(&mut r, SECOND_PEER, SECOND);
        let url = "http://192.0.2.1/firmware-disp.hgfw";
        let body = format!(r#"{{"display_firmware_url":"{url}","display_firmware_offer":true}}"#);
        assert_eq!(
            call(&mut r, "PUT", "settings", body.as_bytes(), ADMIN, false).status,
            200
        );
        r.install_display_firmware(url.into(), package_0_2_1(), [7; 32], 60)
            .unwrap();
        let ask = |r: &mut Relay<Memory>, peer, request: LinkRequest<'_>, uptime| {
            exchange(r, peer, &link::encode_request(&request).unwrap(), uptime).0
        };
        let fetch = |offset| LinkRequest::FirmwareFetch {
            digest: [7; 32],
            offset,
        };
        for (peer, display) in [(PEER, DISPLAY), (SECOND_PEER, SECOND)] {
            assert_eq!(
                exchange(&mut r, peer, &built(display, "0.2.0", None), 100).0,
                welcome(Status::Known)
            );
        }
        // The first display takes the slot; the second is told nothing is on offer and asks again later.
        assert!(matches!(
            ask(&mut r, PEER, LinkRequest::Firmware, 100),
            LinkResponse::Firmware(_)
        ));
        let waits = link::encode_request(&LinkRequest::Firmware).unwrap();
        assert_eq!(
            exchange(&mut r, SECOND_PEER, &waits, 101),
            (LinkResponse::Current, LinkOutcome::FirmwareWaits)
        );
        assert!(matches!(ask(&mut r, PEER, fetch(0), 110), LinkResponse::Chunk { .. }));
        assert_eq!(
            ask(&mut r, SECOND_PEER, LinkRequest::Firmware, 139),
            LinkResponse::Current
        );
        // 30 s after its last fetch the first transfer has stalled: the second display gets its turn, and the first
        // cannot resume beside it.
        assert!(matches!(
            ask(&mut r, SECOND_PEER, LinkRequest::Firmware, 140),
            LinkResponse::Firmware(_)
        ));
        assert_eq!(ask(&mut r, PEER, fetch(480), 141), LinkResponse::Rejected(Reject::Busy));
        // Fetch again drops the held package at once: the transfer is cut, nothing is offered until the new one is in.
        assert_eq!(
            call(&mut r, "POST", "displays/firmware/fetch", b"", ADMIN, false).status,
            202
        );
        assert_eq!(r.display_firmware_held(), None);
        assert_eq!(
            ask(&mut r, SECOND_PEER, fetch(480), 141),
            LinkResponse::Rejected(Reject::Stale)
        );
        assert_eq!(ask(&mut r, PEER, LinkRequest::Firmware, 141), LinkResponse::Current);
        assert_eq!(r.display_firmware_wanted().as_deref(), Some(url));
        r.install_display_firmware(url.into(), package_0_2_1(), [7; 32], 141)
            .unwrap();
        assert!(matches!(
            ask(&mut r, SECOND_PEER, LinkRequest::Firmware, 141),
            LinkResponse::Firmware(_)
        ));
        // The last chunk frees the slot at once.
        let mut offset = 0;
        while let LinkResponse::Chunk { data, .. } = ask(&mut r, SECOND_PEER, fetch(offset), 142) {
            offset += data.len() as u32;
        }
        assert!(offset > 0);
        assert!(matches!(
            ask(&mut r, PEER, LinkRequest::Firmware, 143),
            LinkResponse::Firmware(_)
        ));
    }

    #[test]
    fn forced_display_firmware_goes_by_build() {
        let package = package_0_2_1();
        let mut r = admin();
        enroll(&mut r, PEER);
        let url = "http://192.0.2.1/firmware-disp.hgfw";
        let body = format!(r#"{{"display_firmware_url":"{url}","display_firmware_offer":true}}"#);
        assert_eq!(
            call(&mut r, "PUT", "settings", body.as_bytes(), ADMIN, false).status,
            200
        );
        let text = r.install_display_firmware(url.into(), package, [7; 32], 60).unwrap();
        assert!(text.contains("0.2.1 build 5a5a5a5a"), "{text}");
        // Off, force is not even stored, so older relay firmware still reads the record.
        assert!(!String::from_utf8_lossy(&r.store.bytes).contains("display_firmware_force"));
        let mine = [0x11; 32];
        let check_in = |r: &mut Relay<Memory>, build| {
            assert_eq!(
                exchange(r, PEER, &built(DISPLAY, "0.2.1", build), 70).0,
                welcome(Status::Known)
            );
        };
        // Same version: nothing without force.
        check_in(&mut r, Some(mine));
        assert_eq!(request(&mut r, LinkRequest::Firmware), LinkResponse::Current);
        let force = br#"{"display_firmware_force":true}"#;
        assert_eq!(call(&mut r, "PUT", "settings", force, ADMIN, false).status, 200);
        let LinkResponse::Firmware(offer) = request(&mut r, LinkRequest::Firmware) else {
            panic!("no forced offer")
        };
        assert_eq!((offer.build, offer.force), (Some([0x5a; 32]), true));
        // A display that reports no build cannot be forced.
        check_in(&mut r, None);
        assert_eq!(request(&mut r, LinkRequest::Firmware), LinkResponse::Current);
        // A newer package still reaches it, in the offer without a build.
        let older = built(DISPLAY, "0.2.0", None);
        assert_eq!(exchange(&mut r, PEER, &older, 71).0, welcome(Status::Known));
        let LinkResponse::Firmware(offer) = request(&mut r, LinkRequest::Firmware) else {
            panic!("no offer")
        };
        assert_eq!((offer.build, offer.force), (None, false));
        // Fetch the whole package as the display with a build, then return running it: installed, offer stops.
        check_in(&mut r, Some(mine));
        let mut offset = 0;
        let fetch = |offset| LinkRequest::FirmwareFetch {
            digest: [7; 32],
            offset,
        };
        while let LinkResponse::Chunk { data, .. } = request(&mut r, fetch(offset)) {
            offset += data.len() as u32;
        }
        check_in(&mut r, Some([0x5a; 32]));
        assert_eq!(request(&mut r, LinkRequest::Firmware), LinkResponse::Current);
        let listed = call(&mut r, "GET", "displays", b"", ADMIN, false);
        let listed: serde_json::Value = serde_json::from_slice(&listed.body).unwrap();
        let five_a = "5a".repeat(32);
        assert_eq!(listed["displays"][0]["update"]["installed"], true);
        assert_eq!(listed["displays"][0]["seen"]["build"], five_a.as_str());
        assert_eq!(listed["firmware"]["package"]["build"], five_a.as_str());
        assert_eq!(listed["firmware"]["force"], true);
    }

    #[test]
    fn default_content_reaches_a_display_in_chunks() {
        let mut r = admin();
        enroll(&mut r, PEER);
        assert_eq!(call(&mut r, "PUT", "content", A, EDIT, false).status, 201);
        // Nothing rendered yet: keep what you have.
        assert!(r.needs_rendering());
        assert_eq!(request(&mut r, LinkRequest::Sync), LinkResponse::Current);
        render_now(&mut r);
        let LinkResponse::Offer(offer) = request(&mut r, LinkRequest::Sync) else {
            panic!("no offer")
        };
        assert_eq!((offer.format, offer.width, offer.height), (3, 800, 480));
        let mut stream = Vec::new();
        while stream.len() < offer.bytes as usize {
            let fetch = LinkRequest::Fetch {
                revision: offer.revision,
                offset: stream.len() as u32,
            };
            let LinkResponse::Chunk { offset, data } = request(&mut r, fetch) else {
                panic!("no chunk")
            };
            assert_eq!(offset as usize, stream.len());
            stream.extend_from_slice(data);
        }
        assert_eq!(stream.len(), offer.bytes as usize);
        // Past the end is malformed.
        let past = LinkRequest::Fetch {
            revision: offer.revision,
            offset: offer.bytes,
        };
        assert_eq!(request(&mut r, past), LinkResponse::Rejected(Reject::Malformed));
        let frame = hopaganda_render::Frame::decompress(
            hopaganda_render::Format::Color6,
            800,
            480,
            &stream,
            Some(&offer.fingerprint),
        );
        assert!(frame.is_ok());
        let state = link::FrameState {
            revision: offer.revision,
            fingerprint: offer.fingerprint,
        };
        assert_eq!(request(&mut r, LinkRequest::Stored(state)), LinkResponse::Ack);
        let list: Value = serde_json::from_slice(&call(&mut r, "GET", "displays", b"", ADMIN, false).body).unwrap();
        assert_eq!(list["displays"][0]["seen"]["transferred"], offer.revision);
        assert_eq!(list["displays"][0]["seen"]["stored_current"], true);
        assert_eq!(list["rendered"]["revision"], offer.revision);

        // The next check-in holds the frame: nothing to do.
        exchange(&mut r, PEER, &hello_holding(Some(state)), 70);
        assert_eq!(request(&mut r, LinkRequest::Sync), LinkResponse::Current);

        // New content makes an offer in flight stale, and is offered once rendered.
        assert_eq!(call(&mut r, "PUT", "content", B, EDIT, false).status, 200);
        let stale = LinkRequest::Fetch {
            revision: offer.revision,
            offset: 0,
        };
        assert_eq!(request(&mut r, stale), LinkResponse::Rejected(Reject::Stale));
        render_now(&mut r);
        let LinkResponse::Offer(next) = request(&mut r, LinkRequest::Sync) else {
            panic!("no new offer")
        };
        assert!(next.revision > offer.revision && next.fingerprint != offer.fingerprint);
    }

    #[test]
    fn the_page_previews_the_rendered_frame() {
        let mut r = admin();
        assert_eq!(call(&mut r, "PUT", "content", A, EDIT, false).status, 201);
        assert_eq!(call(&mut r, "GET", "content/frame", b"", EDIT, false).status, 404);
        render_now(&mut r);
        let frame = call(&mut r, "GET", "content/frame", b"", EDIT, false);
        assert_eq!(frame.status, 200);
        let decoded =
            hopaganda_render::Frame::decompress(hopaganda_render::Format::Color6, 800, 480, &frame.body, None);
        assert!(decoded.is_ok());
        assert_eq!(call(&mut r, "GET", "content/frame", b"", "", false).status, 401);
    }

    #[test]
    fn previews_render_unsaved_edits_without_changing_content() {
        let mut r = admin();
        assert_eq!(call(&mut r, "PUT", "content", A, EDIT, false).status, 201);
        let before = content(&mut r);
        assert_eq!(call(&mut r, "GET", "content/preview", b"", EDIT, false).status, 404);
        let edit = json!({"template_id": 2, "template_revision": 1, "values": {"title": "Draft", "body": "Not yet"}});
        let asked = call(
            &mut r,
            "POST",
            "content/preview",
            &serde_json::to_vec(&edit).unwrap(),
            EDIT,
            false,
        );
        assert_eq!(asked.status, 202);
        let Action::Preview(input) = asked.action else {
            panic!("no preview action")
        };
        // The device layer renders off the lock and reports back.
        let answer = r.preview_rendered(crate::render(&input, 0));
        let answer: Value = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(answer["state"], "ready");
        let frame = call(&mut r, "GET", "content/preview", b"", EDIT, false);
        assert_eq!(frame.status, 200);
        assert_eq!(frame.body.len() as u64, answer["bytes"].as_u64().unwrap());
        assert!(
            hopaganda_render::Frame::decompress(hopaganda_render::Format::Color6, 800, 480, &frame.body, None).is_ok()
        );
        // Saved content, its revision and what displays get are untouched.
        assert_eq!(content(&mut r), before);
        assert!(r.needs_rendering());

        // Bad input is refused like a save; content that cannot render is explained, and the old preview dropped.
        assert_eq!(call(&mut r, "POST", "content/preview", b"[]", EDIT, false).status, 400);
        let failed: Value = serde_json::from_slice(&r.preview_rendered(Err("No room".into())).body).unwrap();
        assert_eq!(failed["error"], "No room");
        assert_eq!(call(&mut r, "GET", "content/preview", b"", EDIT, false).status, 404);
        assert_eq!(call(&mut r, "POST", "content/preview", A, "", false).status, 401);
    }

    fn put(r: &mut Relay<Memory>, template_id: u16, values: Value) -> u16 {
        let body = json!({"template_id": template_id, "template_revision": 1, "values": values});
        call(r, "PUT", "content", &serde_json::to_vec(&body).unwrap(), EDIT, false).status
    }

    fn content(r: &mut Relay<Memory>) -> Value {
        serde_json::from_slice(&call(r, "GET", "content", b"", EDIT, false).body).unwrap()
    }

    #[test]
    fn templates_are_stored_rendered_and_previewed() {
        let mut r = admin();
        let wifi = json!({"ssid": "Example-Guest", "passphrase": "example-password", "show_logo": false});
        assert_eq!(put(&mut r, 3, wifi.clone()), 201);
        let saved = content(&mut r);
        assert_eq!(saved["template"]["template_id"], 3);
        assert_eq!(saved["template"]["values"], wifi);
        assert_eq!(saved["rendering"]["state"], "pending");
        render_now(&mut r);
        assert_eq!(content(&mut r)["rendering"]["state"], "ready");
        assert_eq!(call(&mut r, "GET", "content/frame", b"", EDIT, false).status, 200);

        // A stored template survives a reboot.
        let mut rebooted = boot(Some(&r.store.bytes));
        assert_eq!(content(&mut rebooted)["template"]["values"], wifi);

        let pairs = json!({"title": "Opening hours", "pairs": [["Mon–Fri", "9–17"], ["Sat", "10–14"]]});
        assert_eq!(put(&mut r, 5, pairs), 200);
        render_now(&mut r);
        assert_eq!(put(&mut r, 2, json!({"title": "Hi", "body": "**Yo**"})), 200);
        assert_eq!(
            put(&mut r, 4, json!({"body": "Scan me", "qr_text": "https://example.com/"})),
            200
        );
        render_now(&mut r);
        assert_eq!(content(&mut r)["rendering"]["state"], "ready");
    }

    #[test]
    fn guest_wifi_colours_are_revision_2() {
        let mut r = admin();
        let wifi = json!({"ssid": "Example-Guest", "passphrase": "example-password", "show_logo": false,
            "label_color": "red", "scan_color": "green", "heading_align": "right"});
        // Colours and alignment need revision 2; revision 1 refuses them rather than dropping them.
        assert_eq!(put(&mut r, 3, wifi.clone()), 422);
        let body = json!({"template_id": 3, "template_revision": 2, "values": wifi});
        assert_eq!(
            call(
                &mut r,
                "PUT",
                "content",
                &serde_json::to_vec(&body).unwrap(),
                EDIT,
                false
            )
            .status,
            201
        );
        let saved = content(&mut r);
        assert_eq!(saved["template"]["template_revision"], 2);
        assert_eq!(saved["template"]["values"], wifi);
        render_now(&mut r);
        assert_eq!(content(&mut r)["rendering"]["state"], "ready");
        let mut rebooted = boot(Some(&r.store.bytes));
        assert_eq!(content(&mut rebooted)["template"]["values"], wifi);
    }

    #[test]
    fn bad_template_input_is_refused_or_explained() {
        let mut r = admin();
        assert_eq!(put(&mut r, 6, json!({"text": "Hi"})), 422);
        assert_eq!(put(&mut r, 2, json!({"title": "Hi"})), 400);
        assert_eq!(put(&mut r, 2, json!(["Hi", "Yo"])), 400);
        let positional = br#"[2,1,{"title":"Hi","body":"Yo"}]"#;
        assert_eq!(call(&mut r, "PUT", "content", positional, EDIT, false).status, 400);
        let pairs: Vec<Value> = (0..65).map(|_| json!(["a", "b"])).collect();
        assert_ne!(put(&mut r, 5, json!({"title": "T", "pairs": pairs})), 201);
        // Valid on the wire but not drawable: the page learns why.
        assert_eq!(
            put(
                &mut r,
                3,
                json!({"ssid": "Guest", "passphrase": "short", "show_logo": false})
            ),
            201
        );
        let (input, revision) = r.render_input();
        r.set_rendering(input.clone(), crate::render(&input, revision), 1);
        let rendering = &content(&mut r)["rendering"];
        assert_eq!(rendering["state"], "failed");
        assert!(rendering["error"].as_str().unwrap().contains("8–63"));
        assert_eq!(call(&mut r, "GET", "content/frame", b"", EDIT, false).status, 404);
    }

    #[test]
    fn a_rendering_of_old_content_is_dropped() {
        let mut r = admin();
        let (input, revision) = r.render_input();
        assert_eq!(call(&mut r, "PUT", "content", A, EDIT, false).status, 201);
        r.set_rendering(input.clone(), crate::render(&input, revision), 1);
        assert!(r.needs_rendering());
        // Blank content renders too.
        assert_eq!(call(&mut r, "POST", "content/blank", &[], EDIT, false).status, 200);
        assert_eq!(r.render_input().0, crate::RenderInput::Blank);
        render_now(&mut r);
    }

    #[test]
    fn strangers_cannot_sync_or_fetch() {
        let mut r = admin();
        render_now(&mut r);
        let sync = link::encode_request(&LinkRequest::Sync).unwrap();
        assert_eq!(
            exchange(&mut r, OTHER, &sync, 1).0,
            LinkResponse::Rejected(Reject::Unknown)
        );
        let (bytes, _) = r.ble_exchange(PEER, false, None, &sync, 1, None);
        assert_eq!(
            link::decode_response(&bytes),
            Ok(LinkResponse::Rejected(Reject::Unknown))
        );
    }
}

#[test]
fn status_reports_what_the_token_grants() {
    let access = |r: &mut Relay<Memory>, token: &str, ap: bool| {
        let status: Value = serde_json::from_slice(&call(r, "GET", "status", &[], token, ap).body).unwrap();
        (
            status["admin"].clone(),
            status["editor"].clone(),
            status["token_valid"].clone(),
        )
    };
    let mut open = boot(None);
    // An unconfigured relay is open for content everywhere and for administration on the setup network.
    assert_eq!(access(&mut open, "", true), (json!(true), json!(true), json!(false)));
    assert_eq!(access(&mut open, "", false), (json!(false), json!(true), json!(false)));
    let mut r = boot(None);
    setup(&mut r);
    assert_eq!(access(&mut r, ADMIN, false), (json!(true), json!(true), json!(true)));
    assert_eq!(access(&mut r, EDIT, false), (json!(false), json!(true), json!(true)));
    assert_eq!(access(&mut r, "", true), (json!(false), json!(false), json!(false)));
    assert_eq!(
        access(&mut r, "fictional-wrong-token", true),
        (json!(false), json!(false), json!(false))
    );
    assert_eq!(config(&mut r, json!({"content_enabled":false})).status, 200);
    assert_eq!(access(&mut r, EDIT, false), (json!(false), json!(false), json!(true)));
}
