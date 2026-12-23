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
    salts: u8,
    bonds: Vec<(String, Vec<u8>)>,
    staged_bonds: Option<Vec<(String, Vec<u8>)>>,
    identity: Option<DeviceId>,
    uploaded: Option<[u8; 32]>,
    radio_links: Option<Vec<u8>>,
    radio_enabled: bool,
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
    fn salt(&mut self) -> [u8; 16] {
        self.salts += 1;
        [self.salts; 16]
    }
    fn bonds(&self) -> Result<Vec<(String, Vec<u8>)>> {
        Ok(self.bonds.clone())
    }
    fn restore_bonds(&mut self, bonds: &[(String, Vec<u8>)]) -> Result<()> {
        if self.fail {
            return Err(Error::Storage);
        }
        self.staged_bonds = Some(bonds.to_vec());
        Ok(())
    }
    fn adopt_identity(&mut self, id: DeviceId) -> Result<()> {
        if self.fail {
            return Err(Error::Storage);
        }
        self.identity = Some(id);
        Ok(())
    }
    fn uploaded_backup(&self) -> Option<[u8; 32]> {
        self.uploaded
    }
    fn set_uploaded_backup(&mut self, digest: [u8; 32]) -> Result<()> {
        if self.fail {
            return Err(Error::Storage);
        }
        self.uploaded = Some(digest);
        Ok(())
    }
    fn radio_enabled(&self) -> bool {
        self.radio_enabled
    }
    fn set_radio_enabled(&mut self, enabled: bool) -> Result<()> {
        self.radio_enabled = enabled;
        Ok(())
    }
    fn radio_links(&self) -> Option<Vec<u8>> {
        self.radio_links.clone()
    }
    fn set_radio_links(&mut self, links: Option<&[u8]>) -> Result<()> {
        self.radio_links = links.map(<[u8]>::to_vec);
        Ok(())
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
fn relay_hostname_follows_the_shared_rule() {
    let mut r = boot(None);
    setup(&mut r);
    for name in ["lobby.sign_1", "relay-2", ""] {
        assert_eq!(config(&mut r, json!({"hostname": name})).status, 200, "{name}");
    }
    for name in [".lobby", "lobby.", "a..b", "a:b", "lobby sign", &"x".repeat(32)] {
        assert_eq!(config(&mut r, json!({"hostname": name})).status, 422, "{name}");
    }
}

#[test]
fn same_device_backup_includes_keys_atomic_restore_and_corruption_detection() {
    let mut r = boot(None);
    setup(&mut r);
    r.mqtt(&format!("{TOPIC}/text"), b"visitor-secret", true, 1, None)
        .unwrap();
    let backup = call(&mut r, "POST", "backup", &[], ADMIN, false);
    assert_eq!(backup.status, 200);
    let text = str::from_utf8(&backup.body).unwrap();
    for secret in ["dummy-secret", "wifi-secret", "mqtt-secret", "visitor-secret"] {
        assert!(text.contains(secret));
        for path in ["status", "settings", "events", "diagnostics"] {
            let reply = call(&mut r, "GET", path, &[], ADMIN, true);
            assert_eq!(reply.status, 200);
            assert!(!str::from_utf8(&reply.body).unwrap().contains(secret));
        }
    }
    // Tokens exist only as salted hashes, in the record and so in the backup.
    assert!(!text.contains(ADMIN) && !text.contains(EDIT));
    assert!(!str::from_utf8(&r.store.bytes).unwrap().contains(ADMIN));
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
    assert_eq!(fresh.store.bytes, r.store.bytes);
    assert_eq!(fresh.state.settings.private_key, "dummy-secret");
    assert!(fresh.store.identity.is_none());
    // The restored hashes still accept the original tokens.
    assert_eq!(call(&mut fresh, "GET", "settings", &[], ADMIN, false).status, 200);
    assert_eq!(call(&mut fresh, "PUT", "content", A, EDIT, false).status, 200);
    assert!(Relay::open(DeviceId([1; 6]), Memory::default(), Some(&r.store.bytes)).is_err());
    let mut future = fresh.state.clone();
    future.schema += 1;
    assert!(fresh.verify(&fresh.record(&future).unwrap()).is_err());
    let truncated = &backup.body[..backup.body.len() - 1];
    assert_eq!(call(&mut fresh, "POST", "restore", truncated, ADMIN, false).status, 400);
}

#[test]
fn a_backup_from_before_full_backups_still_restores() {
    let mut r = boot(None);
    setup(&mut r);
    let old = r.store.bytes.clone();
    let mut fresh = boot(None);
    assert_eq!(call(&mut fresh, "POST", "restore", &old, "", true).status, 403);
    config(&mut fresh, json!({"admin_token":ADMIN}));
    assert_eq!(call(&mut fresh, "POST", "restore", &old, ADMIN, false).status, 200);
    assert_eq!(fresh.store.bytes, old);
    // Without displays and bonds in the backup, both stay as they are.
    assert!(fresh.store.staged_bonds.is_none());
}

#[test]
fn replacement_takes_over_the_original_identity() {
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
    source.store.bonds = vec![
        ("our_sec_1".into(), vec![1, 2, 3]),
        ("peer_sec_1".into(), vec![4, 5, 6]),
    ];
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
    // The ordinary restore insists on the same relay.
    assert_eq!(
        call(&mut dest, "POST", "restore", &backup.body, TEMP_ADMIN, false).status,
        409
    );
    let mut tampered: Value = serde_json::from_slice(&backup.body).unwrap();
    tampered["state"]["settings"]["hostname"] = json!("tampered");
    let mut bad_bonds: Value = serde_json::from_slice(&backup.body).unwrap();
    bad_bonds["bonds"]["entries"][0]["data"] = json!("0102");
    for bad in [tampered, bad_bonds] {
        assert_eq!(
            call(
                &mut dest,
                "POST",
                "restore/replacement",
                bad.to_string().as_bytes(),
                TEMP_ADMIN,
                false
            )
            .status,
            409
        );
    }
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
    assert!(dest.store.identity.is_none());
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
    assert_eq!(dest.store.identity, Some(ID));
    assert_eq!(dest.store.staged_bonds.as_ref(), Some(&source.store.bonds));

    // From its next start the replacement runs as the original, with everything the original had.
    let mut reopened = Relay::open(ID, Memory::default(), Some(&dest.store.bytes)).unwrap();
    assert_eq!(reopened.state.device, ID.to_string());
    assert_eq!(reopened.state.settings.profiles[0].password, "wifi-secret");
    assert_eq!(reopened.state.settings.ntp, "ntp.example.test");
    assert_eq!(shown(&reopened), "Saved message");
    assert_eq!(reopened.state.revision, source.state.revision);
    assert_eq!(reopened.state.issued_at, source.state.issued_at);
    assert_eq!(reopened.state.settings.private_key, "dummy-secret");
    assert_eq!(reopened.state.sources, source.state.sources);
    assert!(reopened.state.settings.mqtt == source.state.settings.mqtt);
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
    let hostname = |r: &mut Relay<Memory>| {
        let status = call(r, "GET", "status", &[], "", false);
        assert_eq!(status.status, 200);
        serde_json::from_slice::<Value>(&status.body).unwrap()["hostname"].clone()
    };
    assert_eq!(hostname(&mut r), "");
    call(&mut r, "PUT", "settings", br#"{"hostname":"lobby"}"#, ADMIN, false);
    assert_eq!(hostname(&mut r), "lobby");
    assert_eq!(call(&mut r, "GET", "content", &[], "", false).status, 401);
    assert_eq!(call(&mut r, "PUT", "content", B, EDIT, false).status, 201);
    for path in ["ota", "self-test", "identify", "tls-probe", "radio-test"] {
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
    use hopaganda_proto::settings::{DisplaySettings, Field as SettingsField};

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
            settings: None,
            address: None,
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
            settings: None,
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
        // A malformed or unknown zone is refused and the saved one kept.
        for bad in ["Europe/Nowhere", "EET", "EET-2EEST,M13.5.0,M10.5.0"] {
            assert_eq!(config(&mut r, json!({ "time_zone": bad })).status, 422, "{bad}");
        }
        assert_eq!(local(&mut r, 53), Some(330));
        // A zone from the page's list is saved as its rule.
        assert_eq!(config(&mut r, json!({"time_zone":" europe/helsinki "})).status, 200);
        assert_eq!(r.state.settings.time_zone, "EET-2EEST,M3.5.0/3,M10.5.0/4");
    }

    /// A greeting from a display that takes relay settings, holding `held` with `local` fields of its own.
    fn settings_hello(held: Option<[u8; 32]>, local: u32) -> Vec<u8> {
        let request = hello(DISPLAY, "1.1.0");
        let LinkRequest::Hello(mut greeting) = link::decode_request(&request).unwrap() else {
            unreachable!()
        };
        greeting.features = Features(greeting.features.0 | Features::SETTINGS);
        greeting.settings = Some(link::SettingsState {
            fingerprint: held,
            local,
        });
        link::encode_request(&LinkRequest::Hello(greeting)).unwrap()
    }

    fn offer(r: &mut Relay<Memory>, held: Option<[u8; 32]>, local: u32, uptime: u64) -> Option<link::SettingsOffer> {
        match exchange(r, PEER, &settings_hello(held, local), uptime).0 {
            LinkResponse::Welcome { settings, .. } => settings,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn managed_relays_publish_display_status_with_central_revisions() {
        use hopaganda_proto::managed::{DisplayStatus, PowerSource};
        let mut r = admin();
        enroll(&mut r, PEER);
        let greet = |r: &mut Relay<Memory>, uptime: u64| {
            let request = settings_hello(Some([7; 32]), 0);
            let LinkRequest::Hello(mut greeting) = link::decode_request(&request).unwrap() else {
                unreachable!()
            };
            greeting.features = Features(greeting.features.0 | Features::MANAGED);
            greeting.build = Some([0xab; 32]);
            exchange(
                r,
                PEER,
                &link::encode_request(&LinkRequest::Hello(greeting)).unwrap(),
                uptime,
            );
        };
        let statuses = |r: &mut Relay<Memory>, all: bool| -> Vec<DisplayStatus> {
            r.take_display_statuses(all)
                .into_iter()
                .map(|(id, body)| {
                    let status: DisplayStatus = hopaganda_proto::managed::decode(&body).unwrap();
                    assert_eq!(id, status.display.to_string());
                    status
                })
                .collect()
        };
        // Standalone relays publish none.
        greet(&mut r, 50);
        assert!(statuses(&mut r, true).is_empty());

        let url = super::enrollment::URL.as_bytes();
        assert_eq!(call(&mut r, "POST", "managed/enroll", url, ADMIN, false).status, 200);
        super::enrollment::enroll(&mut r);
        let root = r.managed_broker().unwrap().root.clone();
        let topic = |suffix: &str| format!("{root}/relay/{ID}/{suffix}");
        // Awaiting approval: no record.
        greet(&mut r, 55);
        assert!(statuses(&mut r, false).is_empty());
        r.managed_input(&root, &topic("set"), &central(1_797_724_800_000, "Central"), 60, None)
            .unwrap();
        r.managed_input(
            &root,
            &topic("displays"),
            &approved(ID, 1_797_724_860_000, "lobby"),
            61,
            None,
        )
        .unwrap();
        render_now(&mut r);

        greet(&mut r, 62);
        let [status] = statuses(&mut r, false).try_into().unwrap();
        assert_eq!((status.relay, status.display), (ID, DISPLAY));
        assert_eq!(status.observed_ms, Some(5_000_000));
        assert_eq!((status.model.as_str(), status.firmware.as_str()), ("E1002", "1.1.0"));
        assert_eq!(status.build.as_deref(), Some("abababab"));
        assert_eq!(
            (status.power, status.battery_mv),
            (Some(PowerSource::Charging), Some(3900))
        );
        assert!(status.settings.managed && status.settings.offered.is_some());
        assert_eq!(
            (status.settings.held.map(|f| f.0), status.settings.local),
            (Some([7; 32]), 0)
        );
        assert!(!status.settings.adopted());
        assert_eq!((status.content.stored, status.content.applied), (None, None));
        // Nothing changed since: nothing to publish.
        assert!(statuses(&mut r, false).is_empty());

        // Storing the offered frame maps back to the central revision.
        let LinkResponse::Offer(offer) = request(&mut r, LinkRequest::Sync) else {
            panic!("no offer")
        };
        let state = link::FrameState {
            revision: offer.revision,
            fingerprint: offer.fingerprint,
        };
        assert_eq!(request(&mut r, LinkRequest::Stored(state)), LinkResponse::Ack);
        let [status] = statuses(&mut r, false).try_into().unwrap();
        assert_eq!(status.content.stored, Some(1_797_724_800_000));
        // A connect republishes every approved display seen.
        assert_eq!(statuses(&mut r, true).len(), 1);
    }

    #[test]
    fn managed_relays_lock_settings_only_on_displays_that_announce_it() {
        let flag = |r: &mut Relay<Memory>, features: u32, uptime: u64| {
            let request = settings_hello(None, 0);
            let LinkRequest::Hello(mut greeting) = link::decode_request(&request).unwrap() else {
                unreachable!()
            };
            greeting.features = Features(greeting.features.0 | features);
            match exchange(
                r,
                PEER,
                &link::encode_request(&LinkRequest::Hello(greeting)).unwrap(),
                uptime,
            )
            .0
            {
                LinkResponse::Welcome { settings, .. } => settings.map(|s| s.managed),
                other => panic!("{other:?}"),
            }
        };
        let mut r = admin();
        enroll(&mut r, PEER);
        // Standalone relays never set it.
        assert_eq!(flag(&mut r, Features::MANAGED, 50), Some(false));
        let url = super::enrollment::URL.as_bytes();
        assert_eq!(call(&mut r, "POST", "managed/enroll", url, ADMIN, false).status, 200);
        super::enrollment::enroll(&mut r);
        let root = r.managed_broker().unwrap().root.clone();
        let topic = format!("{root}/relay/{ID}/displays");
        r.managed_input(&root, &topic, &approved(ID, 1_797_724_850_000, "lobby"), 60, None)
            .unwrap();
        assert_eq!(flag(&mut r, Features::MANAGED, 61), Some(true));
        assert_eq!(flag(&mut r, 0, 62), Some(false));
    }

    fn record(r: &mut Relay<Memory>) -> DisplaySettings {
        match request(r, LinkRequest::Settings) {
            LinkResponse::Settings(bytes) => DisplaySettings::decode(bytes).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    /// Central content for the relay at `revision`.
    fn central(revision: u64, text: &str) -> Vec<u8> {
        hopaganda_proto::encode(&hopaganda_proto::Message::Content(Content {
            target: Target::Relay(ID),
            revision,
            issued_at: Some(revision / 1000),
            operation: Operation::PlainText(text.to_owned().into()),
        }))
        .unwrap()
    }

    fn approved(relay: DeviceId, revision: u64, name: &str) -> Vec<u8> {
        format!(
            r#"{{"v":1,"relay":"{relay}","revision":{revision},"issued_ms":{revision},"displays":[{{"display":"{DISPLAY}","name":"{name}"}}]}}"#
        )
        .into_bytes()
    }

    fn reported(r: &mut Relay<Memory>) -> hopaganda_proto::managed::ConfigReported {
        hopaganda_proto::managed::decode(
            &r.config_reported(Some(1_797_724_900_000), Some("Example".into()))
                .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn managed_relays_submit_displays_awaiting_approval() {
        use crate::managed::Outcome;
        let managed = || {
            let mut r = admin();
            enroll(&mut r, PEER);
            let url = super::enrollment::URL.as_bytes();
            assert_eq!(call(&mut r, "POST", "managed/enroll", url, ADMIN, false).status, 200);
            super::enrollment::enroll(&mut r);
            r
        };
        let answer = |status: u16, body: &str| Outcome::Answer {
            cert: [7; 32],
            status,
            body: body.as_bytes().to_vec(),
            retry_after_s: None,
        };
        let mut r = managed();
        let job = r.pairing_due(60).unwrap();
        assert_eq!((job.request.display, job.to.port), (DISPLAY, 8443));
        assert_eq!(job.request.model, listed(&mut r)["model"].as_str().unwrap());
        let sent: hopaganda_proto::managed::PairingRequest = hopaganda_proto::managed::decode(&job.body).unwrap();
        assert_eq!(sent, job.request);
        // Failures back off; an answer holds until the broker reconnects.
        let failed = Outcome::Unreachable {
            cert: None,
            reason: "timeout".into(),
        };
        assert_eq!(r.pairing_answer(&job, failed, 60), "timeout; trying again in 5 s");
        assert!(r.pairing_due(64).is_none());
        let job = r.pairing_due(65).unwrap();
        let pending = r.pairing_answer(&job, answer(200, r#"{"state":"pending"}"#), 65);
        assert_eq!(pending, "awaiting approval in Politburo");
        assert!(r.pairing_due(66).is_none());
        r.resubmit_pairings();
        assert!(r.pairing_due(67).is_some());
        // Approval comes with the display list; an approved display is not submitted.
        let root = r.managed_broker().unwrap().root.clone();
        let topic = format!("{root}/relay/{ID}/displays");
        r.managed_input(&root, &topic, &approved(ID, 1_797_724_850_000, "lobby"), 68, None)
            .unwrap();
        r.resubmit_pairings();
        assert!(r.pairing_due(69).is_none());

        // A rejection removes the pairing at the display's next check-in.
        let mut r = managed();
        let job = r.pairing_due(60).unwrap();
        let rejected = r.pairing_answer(&job, answer(200, r#"{"state":"rejected"}"#), 60);
        assert_eq!(rejected, "rejected in Politburo; removing it at its next check-in");
        assert_eq!(listed(&mut r)["removing"], true);
        r.resubmit_pairings();
        assert!(r.pairing_due(61).is_none());
        // Standalone relays submit nothing.
        let mut r = admin();
        enroll(&mut r, PEER);
        assert!(r.pairing_due(60).is_none());
    }

    #[test]
    fn politburo_opens_pairing_windows_and_the_display_names_its_request() {
        use hopaganda_proto::managed::{self as central, CommandRefusal, CommandReport, CommandState};
        let mut r = admin();
        let url = super::enrollment::URL.as_bytes();
        assert_eq!(call(&mut r, "POST", "managed/enroll", url, ADMIN, false).status, 200);
        super::enrollment::enroll(&mut r);
        // The status offers pairing from Politburo once the broker has granted the command subscription.
        let features = |r: &Relay<Memory>| {
            let status = r.managed_status(70, None, None, None, [0; 3]).unwrap();
            central::decode::<central::RelayStatus>(&status).unwrap().features
        };
        assert!(features(&r).is_empty());
        r.remote_pairing = true;
        assert_eq!(features(&r), [central::FEATURE_REMOTE_PAIRING]);
        let root = r.managed_broker().unwrap().root.clone();
        let topic = format!("{root}/relay/{ID}/command");
        let now: u64 = 1_797_724_900;
        let command = |request: u64, op: &str| {
            format!(
                r#"{{"v":1,"relay":"{ID}","request":{request},"issued_ms":{},"expires_ms":{},"op":{op}}}"#,
                now * 1000,
                now * 1000 + 60_000
            )
            .into_bytes()
        };
        let pair = |request| command(request, r#"{"pair":{"code":"012345"}}"#);
        let cancel = |request| command(request, r#""cancel_pair""#);
        let reports = |r: &mut Relay<Memory>| -> Vec<(u64, CommandState, Option<CommandRefusal>, u8)> {
            r.take_command_reports(Some(now * 1000))
                .iter()
                .map(|bytes| {
                    let report: CommandReport = central::decode(bytes).unwrap();
                    assert_eq!((report.relay, report.observed_ms), (ID, Some(now * 1000)));
                    (report.request, report.state, report.reason, report.failures)
                })
                .collect()
        };

        // Without a clock the relay cannot check expiry; a late command is refused too.
        r.managed_input(&root, &topic, &pair(7), 60, None).unwrap();
        r.managed_input(&root, &topic, &pair(8), 60, Some(now + 61)).unwrap();
        assert_eq!(
            reports(&mut r),
            [
                (7, CommandState::Refused, Some(CommandRefusal::NoClock), 0),
                (8, CommandState::Refused, Some(CommandRefusal::Expired), 0)
            ]
        );
        assert_eq!(r.enrolling(60), None);
        // Another relay's command is an error and changes nothing.
        let other = String::from_utf8(pair(20))
            .unwrap()
            .replace(&ID.to_string(), "0a1b2c3d4e5f");
        assert!(r.managed_input(&root, &topic, other.as_bytes(), 60, Some(now)).is_err());

        // The window opens with the code; a QoS 1 repeat is ignored and a second request finds it busy.
        r.managed_input(&root, &topic, &pair(9), 60, Some(now)).unwrap();
        assert_eq!(r.enrolling(61), Some(12345));
        r.managed_input(&root, &topic, &pair(9), 61, Some(now)).unwrap();
        r.managed_input(&root, &topic, &pair(10), 61, Some(now)).unwrap();
        assert_eq!(
            reports(&mut r),
            [
                (9, CommandState::Opened, None, 0),
                (10, CommandState::Refused, Some(CommandRefusal::Busy), 0)
            ]
        );

        // A failed pairing is reported, then the display enrolls and its submission names the request.
        r.ble_paired(OTHER, false, 62);
        assert_eq!(reports(&mut r), [(9, CommandState::Failed, None, 1)]);
        assert!(r.ble_peer_allowed(PEER, 63));
        r.ble_paired(PEER, true, 63);
        let (response, _) = exchange(&mut r, PEER, &hello(DISPLAY, "0.1.0"), 64);
        assert!(matches!(
            response,
            LinkResponse::Welcome {
                status: Status::Enrolled,
                ..
            }
        ));
        let enrolled = r.take_command_reports(None);
        let report: CommandReport = central::decode(&enrolled[0]).unwrap();
        assert_eq!(
            (
                report.request,
                report.state,
                report.failures,
                report.display,
                report.observed_ms
            ),
            (9, CommandState::Enrolled, 1, Some(DISPLAY), None)
        );
        let job = r.pairing_due(65).unwrap();
        assert_eq!((job.request.display, job.request.request), (DISPLAY, Some(9)));
        assert!(String::from_utf8(job.body.clone()).unwrap().contains(r#""request":9"#));

        // Cancel closes only the window its own request opened.
        r.managed_input(&root, &topic, &pair(11), 70, Some(now)).unwrap();
        r.managed_input(&root, &topic, &cancel(10), 71, Some(now)).unwrap();
        assert_eq!(r.enrolling(71), Some(12345));
        r.managed_input(&root, &topic, &cancel(11), 71, Some(now)).unwrap();
        assert_eq!(r.enrolling(72), None);
        assert_eq!(
            reports(&mut r),
            [
                (11, CommandState::Opened, None, 0),
                (11, CommandState::Cancelled, None, 0)
            ]
        );

        // An unused window expires, and a code typed on the relay replaces Politburo's window.
        r.managed_input(&root, &topic, &pair(12), 100, Some(now)).unwrap();
        assert_eq!(r.enrolling(100 + ENROLL_WINDOW_S), None);
        // The local page's calls run at uptime 42.
        r.managed_input(&root, &topic, &pair(13), 40, Some(now)).unwrap();
        let local = call(&mut r, "POST", "displays/enroll", br#"{"code":"654321"}"#, ADMIN, false);
        assert_eq!(local.status, 202);
        assert_eq!(r.enrolling(43), Some(654321));
        assert_eq!(
            reports(&mut r),
            [
                (12, CommandState::Opened, None, 0),
                (12, CommandState::Expired, None, 0),
                (13, CommandState::Opened, None, 0),
                (13, CommandState::Cancelled, None, 0)
            ]
        );
        // A local window is not Politburo's to cancel, and reports nothing.
        r.managed_input(&root, &topic, &cancel(13), 44, Some(now)).unwrap();
        assert_eq!(r.enrolling(44), Some(654321));
        assert!(reports(&mut r).is_empty());
    }

    #[test]
    fn managed_relays_serve_central_content_to_approved_displays_only() {
        use hopaganda_proto::managed::{Refusal, Refused};
        let mut r = admin();
        enroll(&mut r, PEER);
        assert_eq!(call(&mut r, "PUT", "content", A, EDIT, false).status, 201);
        assert_eq!(
            call(
                &mut r,
                "POST",
                "managed/enroll",
                super::enrollment::URL.as_bytes(),
                ADMIN,
                false
            )
            .status,
            200
        );
        super::enrollment::enroll(&mut r);
        let root = r.managed_broker().unwrap().root.clone();
        let topic = |suffix: &str| format!("{root}/relay/{ID}/{suffix}");

        // Not approved yet: the display keeps what it has and gets no offer.
        render_now(&mut r);
        exchange(&mut r, PEER, &hello(DISPLAY, "0.2.0"), 55);
        assert_eq!(request(&mut r, LinkRequest::Sync), LinkResponse::Current);
        assert_eq!(r.managed_acceptance(), None);

        // Central content replaces the local default under a new local revision.
        let local = r.state.revision;
        r.managed_input(
            &root,
            &topic("set"),
            &central(1_797_724_800_000, "Central"),
            60,
            Some(1_797_724_801),
        )
        .unwrap();
        assert_eq!(r.state.revision, local + 1);
        assert!(r.report_pending && r.content_changed);
        let Message::Report(report) = hopaganda_proto::decode(&r.managed_acceptance().unwrap()).unwrap() else {
            panic!("not a report")
        };
        assert_eq!(
            (report.revision, report.result),
            (1_797_724_800_000, ReportResult::Accepted)
        );
        // As a bridge the relay passes it on over LoRa. It cannot be a remote relay: Politburo has its content.
        call(&mut r, "PUT", "radio", br#"{"enabled":true}"#, ADMIN, false);
        let far = DeviceId([2, 0, 0, 0, 0, 9]);
        for (role, status) in [("remote", 409), ("bridge", 200)] {
            let body = json!({"role":role,"key":"5c".repeat(32)}).to_string();
            let path = format!("radio-links/{far}");
            assert_eq!(call(&mut r, "PUT", &path, body.as_bytes(), ADMIN, false).status, status);
        }
        let mut remote = Relay::open(far, Memory::default(), None).unwrap();
        remote
            .accept_radio_content(&r.radio_content(far).unwrap().record, 60)
            .unwrap();
        assert_eq!(remote.state.directive, r.state.directive);
        // A retained replay, a stale copy and a conflict leave it alone.
        r.managed_input(&root, &topic("set"), &central(1_797_724_800_000, "Central"), 61, None)
            .unwrap();
        r.managed_input(&root, &topic("set"), &central(1_797_724_700_000, "Old"), 61, None)
            .unwrap();
        assert!(
            r.managed_input(&root, &topic("set"), &central(1_797_724_800_000, "Other"), 61, None)
                .is_err()
        );
        assert_eq!(r.state.revision, local + 1);

        // Approval: the display list names the display, which then gets the central content.
        assert_eq!(reported(&mut r).displays, Default::default());
        r.managed_input(
            &root,
            &topic("displays"),
            &approved(ID, 1_797_724_860_000, "lobby"),
            62,
            Some(1_797_724_862),
        )
        .unwrap();
        assert!(r.intake.report_pending);
        assert_eq!(listed(&mut r)["name"], "lobby");
        render_now(&mut r);
        assert!(matches!(request(&mut r, LinkRequest::Sync), LinkResponse::Offer(_)));
        let report = reported(&mut r);
        assert_eq!(
            (report.displays.revision, report.observed_ms, report.ssid.as_deref()),
            (Some(1_797_724_860_000), Some(1_797_724_862_000), Some("Example"))
        );

        // Refusals: a conflict at the same revision, another relay, an invalid record. Each stands until a later
        // revision is accepted.
        let conflict = r.managed_input(
            &root,
            &topic("displays"),
            &approved(ID, 1_797_724_860_000, "hall"),
            63,
            None,
        );
        assert!(conflict.is_err());
        let refused = |reason, revision| Some(Refused { revision, reason });
        assert_eq!(
            reported(&mut r).displays.refused,
            refused(Refusal::RevisionConflict, 1_797_724_860_000)
        );
        let other = DeviceId([1, 2, 3, 4, 5, 6]);
        assert!(
            r.managed_input(
                &root,
                &topic("displays"),
                &approved(other, 1_797_724_870_000, "x"),
                64,
                None
            )
            .is_err()
        );
        assert_eq!(
            reported(&mut r).displays.refused,
            refused(Refusal::WrongTarget, 1_797_724_870_000)
        );
        let invalid = approved(ID, 1_797_724_880_000, "not a hostname!");
        assert!(r.managed_input(&root, &topic("displays"), &invalid, 65, None).is_err());
        assert_eq!(
            reported(&mut r).displays.refused,
            refused(Refusal::Invalid, 1_797_724_880_000)
        );
        r.managed_input(
            &root,
            &topic("displays"),
            &approved(ID, 1_797_724_890_000, "hall"),
            66,
            None,
        )
        .unwrap();
        let report = reported(&mut r);
        assert_eq!(
            (report.displays.revision, report.displays.refused),
            (Some(1_797_724_890_000), None)
        );

        // All of it survives a restart; an empty list withdraws the approval.
        let displays = r.store.displays.clone();
        let mut r = boot(Some(&r.store.bytes));
        r.load_displays(Some(&displays));
        assert_eq!(r.state.managed.as_ref().unwrap().content, Some(1_797_724_800_000));
        let none =
            format!(r#"{{"v":1,"relay":"{ID}","revision":1797724900000,"issued_ms":1797724900000,"displays":[]}}"#);
        r.managed_input(&root, &topic("displays"), none.as_bytes(), 70, None)
            .unwrap();
        render_now(&mut r);
        exchange(&mut r, PEER, &hello(DISPLAY, "0.2.0"), 71);
        assert_eq!(request(&mut r, LinkRequest::Sync), LinkResponse::Current);
    }

    fn listed(r: &mut Relay<Memory>) -> Value {
        let list: Value = serde_json::from_slice(&call(r, "GET", "displays", &[], ADMIN, false).body).unwrap();
        list["displays"][0].clone()
    }

    #[test]
    fn displays_inherit_the_relay_defaults_with_their_name() {
        let mut r = admin();
        enroll(&mut r, PEER);
        // Displays that do not announce settings get none and cannot ask.
        assert_eq!(
            welcome(Status::Known),
            exchange(&mut r, PEER, &hello(DISPLAY, "1.0.0"), 50).0
        );
        assert_eq!(
            request(&mut r, LinkRequest::Settings),
            LinkResponse::Rejected(Reject::Unsupported)
        );
        assert!(listed(&mut r)["settings"].is_null());

        // A relay with nothing saved offers the firmware defaults.
        let first = offer(&mut r, None, 0, 51).unwrap();
        assert!(!first.reset_local);
        assert_eq!(record(&mut r), DisplaySettings::defaults());
        assert_eq!(listed(&mut r)["settings"]["current"], false);
        assert_eq!(offer(&mut r, Some(first.fingerprint), 0x1001, 52), Some(first));
        let state = listed(&mut r);
        assert_eq!(state["settings"]["current"], true);
        assert_eq!(state["settings"]["local"], json!(["profiles", "sounds"]));

        // A name becomes the hostname, which changes the record.
        let rename = |r: &mut Relay<Memory>, name: &str| {
            let body = json!({"name": name}).to_string();
            call(r, "PUT", &format!("displays/{DISPLAY}"), body.as_bytes(), ADMIN, false).status
        };
        assert_eq!(rename(&mut r, "lobby..sign"), 422);
        assert_eq!(rename(&mut r, "lobby-sign"), 200);
        assert_eq!(listed(&mut r)["name"], "lobby-sign");
        let named = offer(&mut r, Some(first.fingerprint), 0, 53).unwrap();
        assert_ne!(named.fingerprint, first.fingerprint);
        assert_eq!(record(&mut r).hostname.as_deref(), Some("lobby-sign"));

        // Defaults change field by field; Wi-Fi passwords and the token stay write-only.
        let change = json!({"display":{"sounds":false,"profiles":[{"ssid":"Site","password":"site-secret"}],
            "admin_token":"display-admin-token"}});
        assert_eq!(config(&mut r, change).status, 200);
        let settings = call(&mut r, "GET", "settings", &[], ADMIN, false);
        let text = str::from_utf8(&settings.body).unwrap();
        assert!(!text.contains("site-secret") && !text.contains("display-admin-token"));
        let shown: Value = serde_json::from_slice(&settings.body).unwrap();
        assert_eq!(shown["display"]["admin_token"], true);
        assert_eq!(shown["display"]["sounds"], false);
        let sent = record(&mut r);
        assert_eq!(sent.sounds, Some(false));
        assert_eq!(sent.checkin_battery_s, Some(1800));
        assert!(sent.admin_token.unwrap().verify("display-admin-token"));
        // Reordering keeps each password; a new network needs one; null withdraws the token.
        let keep = json!({"display":{"profiles":[{"ssid":"Other","password":"other-secret"},{"ssid":"Site"}]}});
        assert_eq!(config(&mut r, keep).status, 200);
        assert_eq!(record(&mut r).profiles.unwrap()[1].password, "site-secret");
        for bad in [
            json!({"display":{"profiles":[{"ssid":"New"}]}}),
            json!({"display":{"checkin_usb_s":5}}),
            json!({"display":{"admin_token":"short"}}),
            json!({"display":{"hostname":"everyone"}}),
        ] {
            assert_eq!(config(&mut r, bad.clone()).status, 422, "{bad}");
        }
        assert_eq!(config(&mut r, json!({"display":{"unknown":1}})).status, 400);
        assert_eq!(config(&mut r, json!({"display":{"admin_token":null}})).status, 200);
        assert_eq!(record(&mut r).admin_token, None);
        // The defaults survive a restart.
        let mut reopened = boot(Some(&r.store.bytes));
        assert_eq!(reopened.state.settings.display.sounds, Some(false));
        assert_eq!(call(&mut reopened, "GET", "settings", &[], ADMIN, false).status, 200);
    }

    #[test]
    fn a_display_in_maintenance_links_to_its_page_until_it_leaves_or_goes_quiet() {
        let mut r = admin();
        enroll(&mut r, PEER);
        let greet = |address: Option<[u8; 4]>, local: u32| {
            let request = settings_hello(None, local);
            let LinkRequest::Hello(mut greeting) = link::decode_request(&request).unwrap() else {
                unreachable!()
            };
            greeting.start = Start::Maintenance;
            greeting.address = address;
            link::encode_request(&LinkRequest::Hello(greeting)).unwrap()
        };
        let page = |r: &mut Relay<Memory>, uptime: u64| r.displays_json(uptime)["displays"][0]["maintenance"].clone();
        exchange(&mut r, PEER, &greet(Some([192, 0, 2, 17]), 0), 100);
        assert_eq!(page(&mut r, 130), json!({"url": "http://192.0.2.17/", "ago_s": 30}));
        // Charging is external power: two USB intervals of 60 s, the jitter of 120 s and a minute to spare.
        assert!(!page(&mut r, 400).is_null());
        assert!(page(&mut r, 401).is_null());
        // Leaving maintenance, the display checks in without an address and the link goes at once.
        exchange(&mut r, PEER, &greet(Some([192, 0, 2, 17]), 0), 500);
        exchange(&mut r, PEER, &greet(None, 0), 510);
        assert!(page(&mut r, 511).is_null());
        // A display with its own check-in interval may wait up to a day.
        exchange(
            &mut r,
            PEER,
            &greet(Some([192, 0, 2, 17]), SettingsField::CheckinUsbS.bit()),
            600,
        );
        assert!(!page(&mut r, 600 + 2 * 86_400).is_null());
    }

    #[test]
    fn a_maintenance_request_goes_out_once_and_can_be_withdrawn() {
        let mut r = admin();
        enroll(&mut r, PEER);
        let path = format!("displays/{DISPLAY}/maintenance");
        // Displays that do not take settings cannot be told.
        assert_eq!(call(&mut r, "POST", &path, &[], ADMIN, false).status, 422);
        let held = offer(&mut r, None, 0, 50).unwrap().fingerprint;
        assert_eq!(call(&mut r, "POST", &path, &[], ADMIN, false).status, 200);
        assert_eq!(listed(&mut r)["maintenance_requested"], true);
        assert_eq!(call(&mut r, "DELETE", &path, &[], ADMIN, false).status, 200);
        assert_eq!(listed(&mut r)["maintenance_requested"], false);
        assert!(!offer(&mut r, Some(held), 0, 51).unwrap().maintenance);
        assert_eq!(call(&mut r, "POST", &path, &[], ADMIN, false).status, 200);
        let told = offer(&mut r, Some(held), 0, 52).unwrap();
        assert!(told.maintenance && !told.reset_local);
        assert!(!offer(&mut r, Some(held), 0, 53).unwrap().maintenance);
        assert_eq!(listed(&mut r)["maintenance_requested"], false);
        // Only the administrator asks, and only for a known display.
        assert_eq!(
            call(&mut r, "POST", &path, &[], "wrong-token-wrong-token", false).status,
            403
        );
        assert_eq!(
            call(&mut r, "POST", "displays/001122334455/maintenance", &[], ADMIN, false).status,
            404
        );
    }

    #[test]
    fn a_reset_request_goes_out_once() {
        let mut r = admin();
        enroll(&mut r, PEER);
        let held = offer(&mut r, None, 0, 50).unwrap().fingerprint;
        let reset = format!("displays/{DISPLAY}/reset-settings");
        assert_eq!(call(&mut r, "POST", &reset, &[], ADMIN, false).status, 200);
        assert_eq!(listed(&mut r)["settings"]["reset_pending"], true);
        // It survives a restart until the display has been told.
        let mut r = {
            let mut reopened = boot(Some(&r.store.bytes));
            reopened.load_displays(Some(&r.store.displays));
            reopened
        };
        assert!(offer(&mut r, Some(held), 0x10, 51).unwrap().reset_local);
        assert!(!offer(&mut r, Some(held), 0, 52).unwrap().reset_local);
        assert_eq!(listed(&mut r)["settings"]["reset_pending"], false);
        // Every display at once, as the Settings tab asks after saving defaults.
        assert_eq!(
            call(&mut r, "POST", "displays/reset-settings", &[], ADMIN, false).status,
            200
        );
        assert!(offer(&mut r, Some(held), 0, 53).unwrap().reset_local);
        assert_eq!(
            call(
                &mut r,
                "POST",
                "displays/001122334455/reset-settings",
                &[],
                ADMIN,
                false
            )
            .status,
            404
        );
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

    #[test]
    fn managed_relays_take_display_firmware_from_politburo_by_digest() {
        use hopaganda_proto::managed::PackageState;
        let mut r = admin();
        enroll(&mut r, PEER);
        let url = super::enrollment::URL.as_bytes();
        assert_eq!(call(&mut r, "POST", "managed/enroll", url, ADMIN, false).status, 200);
        super::enrollment::enroll(&mut r);
        let root = r.managed_broker().unwrap().root.clone();
        let topic = |suffix: &str| format!("{root}/relay/{ID}/{suffix}");
        r.managed_input(
            &root,
            &topic("displays"),
            &approved(ID, 1_797_724_850_000, "lobby"),
            60,
            None,
        )
        .unwrap();
        let package = package_0_2_1();
        let digest = r.store.digest(&package).unwrap();
        let hex = |d: &[u8; 32]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let config = |revision: u64, sha256: &[u8; 32]| {
            json!({"v":1,"relay":ID.to_string(),"revision":revision,"issued_ms":revision,
                "relay_settings":{"time_zone":"","hostname":"","ntp":"","oled_timeout_s":300,"heartbeat_s":60,
                    "telemetry_s":300,"wifi":[{"ssid":"fictional","password":"wifi-secret"}],
                    "display_firmware":{"sha256":hex(sha256),"bytes":package.len()}},
                "display_defaults":{}})
            .to_string()
            .into_bytes()
        };
        let status = |r: &Relay<Memory>| {
            let status: hopaganda_proto::managed::RelayStatus =
                hopaganda_proto::managed::decode(&r.managed_status(70, None, None, None, [0; 3]).unwrap()).unwrap();
            status.display_firmware.map(|p| (p.sha256.0, p.state))
        };
        assert_eq!(status(&r), None);

        // The settings name the package: fetched from Politburo by digest, checked, then offered.
        r.managed_input(&root, &topic("config"), &config(1_797_724_860_000, &digest), 61, None)
            .unwrap();
        let label = format!("politburo:{}", hex(&digest));
        assert_eq!(r.display_firmware_wanted().as_deref(), Some(label.as_str()));
        let Some(crate::PackageSource::Politburo { sha256, bytes, to }) = r.display_firmware_fetch() else {
            panic!("not fetched from Politburo")
        };
        assert_eq!((sha256, bytes as usize, to.port), (digest, package.len(), 8443));
        assert_eq!(status(&r), Some((digest, PackageState::Fetching)));
        r.install_display_firmware(label.clone(), package.clone(), digest, 62)
            .unwrap();
        assert_eq!(status(&r), Some((digest, PackageState::Ready)));
        assert_eq!(r.display_firmware_wanted(), None);
        exchange(&mut r, PEER, &hello(DISPLAY, "0.2.0"), 63);
        let LinkResponse::Firmware(offer) = request(&mut r, LinkRequest::Firmware) else {
            panic!("no firmware offer")
        };
        assert_eq!((offer.version, offer.digest, offer.force), ("0.2.1", digest, false));

        // A display without the managed feature gets another build of the same version, forced. One with it, one
        // running the build and one running a newer version get nothing.
        let firmware = |r: &mut Relay<Memory>, version: &str, build: [u8; 32], features: u32, uptime: u64| {
            let hello = built(DISPLAY, version, Some(build));
            let LinkRequest::Hello(mut greeting) = link::decode_request(&hello).unwrap() else {
                unreachable!()
            };
            greeting.features = Features(greeting.features.0 | features);
            exchange(
                r,
                PEER,
                &link::encode_request(&LinkRequest::Hello(greeting)).unwrap(),
                uptime,
            );
            match request(r, LinkRequest::Firmware) {
                LinkResponse::Firmware(offer) => Some(offer.force),
                LinkResponse::Current => None,
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(firmware(&mut r, "0.2.1", [1; 32], 0, 63), Some(true));
        let managed = Features::SETTINGS | Features::MANAGED;
        assert_eq!(firmware(&mut r, "0.2.1", [1; 32], managed, 63), None);
        assert_eq!(firmware(&mut r, "0.2.1", [0x5a; 32], 0, 63), None);
        assert_eq!(firmware(&mut r, "0.3.0", [1; 32], 0, 63), None);

        // Another file replaces it. One whose bytes do not match is invalid and not fetched again.
        let other = [3; 32];
        r.managed_input(&root, &topic("config"), &config(1_797_724_870_000, &other), 64, None)
            .unwrap();
        assert_eq!(status(&r), Some((other, PackageState::Fetching)));
        let label = format!("politburo:{}", hex(&other));
        assert!(r.install_display_firmware(label, package.clone(), digest, 65).is_err());
        assert_eq!(status(&r), Some((other, PackageState::Invalid)));
        assert_eq!(r.display_firmware_wanted(), None);
        exchange(&mut r, PEER, &hello(DISPLAY, "0.2.0"), 66);
        assert_eq!(request(&mut r, LinkRequest::Firmware), LinkResponse::Current);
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
            ask(&mut r, SECOND_PEER, LinkRequest::Firmware, 199),
            LinkResponse::Current
        );
        // 90 s after its last fetch the first transfer has stalled: the second display gets its turn, and the first
        // cannot resume beside it.
        assert!(matches!(
            ask(&mut r, SECOND_PEER, LinkRequest::Firmware, 200),
            LinkResponse::Firmware(_)
        ));
        assert_eq!(ask(&mut r, PEER, fetch(480), 201), LinkResponse::Rejected(Reject::Busy));
        // Fetch again drops the held package at once: the transfer is cut, nothing is offered until the new one is in.
        assert_eq!(
            call(&mut r, "POST", "displays/firmware/fetch", b"", ADMIN, false).status,
            202
        );
        assert_eq!(r.display_firmware_held(), None);
        assert_eq!(
            ask(&mut r, SECOND_PEER, fetch(480), 201),
            LinkResponse::Rejected(Reject::Stale)
        );
        assert_eq!(ask(&mut r, PEER, LinkRequest::Firmware, 201), LinkResponse::Current);
        assert_eq!(r.display_firmware_wanted().as_deref(), Some(url));
        r.install_display_firmware(url.into(), package_0_2_1(), [7; 32], 201)
            .unwrap();
        assert!(matches!(
            ask(&mut r, SECOND_PEER, LinkRequest::Firmware, 201),
            LinkResponse::Firmware(_)
        ));
        // The last chunk frees the slot at once.
        let mut offset = 0;
        while let LinkResponse::Chunk { data, .. } = ask(&mut r, SECOND_PEER, fetch(offset), 202) {
            offset += data.len() as u32;
        }
        assert!(offset > 0);
        assert!(matches!(
            ask(&mut r, PEER, LinkRequest::Firmware, 203),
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

#[test]
fn plain_tokens_from_older_records_work_until_settings_are_saved() {
    let r = boot(None);
    let record = String::from_utf8(r.record(&r.state).unwrap()).unwrap();
    let (state, _) = record
        .strip_prefix(r#"{"state":"#)
        .and_then(|rest| rest.rsplit_once(r#","sha256":"#))
        .unwrap();
    // As firmware before token hashing wrote it.
    let old = state.replace(
        r#""admin_token":"","content_token":"""#,
        &format!(r#""admin_token":"{ADMIN}","content_token":"{EDIT}""#),
    );
    assert_ne!(old, state);
    let digest = Memory::default().digest(old.as_bytes()).unwrap();
    let archive = format!(
        r#"{{"state":{old},"sha256":{}}}"#,
        serde_json::to_string(&digest).unwrap()
    );
    let mut r = Relay::open(ID, Memory::default(), Some(archive.as_bytes())).unwrap();
    assert_eq!(call(&mut r, "GET", "settings", &[], ADMIN, false).status, 200);
    assert_eq!(call(&mut r, "GET", "settings", &[], EDIT, false).status, 403);
    assert_eq!(call(&mut r, "PUT", "content", A, EDIT, false).status, 201);
    // Content changes keep the record readable by that firmware.
    assert!(str::from_utf8(&r.store.bytes).unwrap().contains(ADMIN));
    assert_eq!(config(&mut r, json!({"oled_timeout":60})).status, 200);
    let stored = str::from_utf8(&r.store.bytes).unwrap();
    assert!(!stored.contains(ADMIN) && !stored.contains(EDIT));
    assert_eq!(call(&mut r, "GET", "settings", &[], ADMIN, false).status, 200);
    assert_eq!(call(&mut r, "PUT", "content", B, EDIT, false).status, 200);
    // The two tokens may not be the same, even with one of them already hashed.
    assert_eq!(config(&mut r, json!({"content_token":ADMIN})).status, 422);
}

#[test]
fn ota_requests() {
    let mut r = boot(None);
    setup(&mut r);
    let pin = "ab".repeat(32);
    let body = format!(r#"{{"url":"https://192.0.2.1:8443/relay.bin","pin":"{pin}"}}"#);
    assert_eq!(call(&mut r, "POST", "ota", body.as_bytes(), EDIT, false).status, 403);
    let queued = call(&mut r, "POST", "ota", body.as_bytes(), ADMIN, false);
    assert_eq!(queued.status, 202);
    assert_eq!(
        queued.action,
        Action::Ota(OtaRequest {
            url: "https://192.0.2.1:8443/relay.bin".into(),
            pin: Some([0xab; 32]),
        })
    );
    for good in [
        r#"{"url":"http://192.0.2.1/relay.bin"}"#,
        r#"{"url":"https://updates.example.net/relay.bin"}"#,
    ] {
        assert_eq!(
            OtaRequest::parse(good.as_bytes()).ok().map(|u| u.pin),
            Some(None),
            "{good}"
        );
    }
    for bad in [
        format!(r#"{{"url":"http://192.0.2.1/relay.bin","pin":"{pin}"}}"#),
        r#"{"url":"ftp://192.0.2.1/relay.bin"}"#.into(),
        r#"{"url":"https://user@192.0.2.1/relay.bin"}"#.into(),
        r#"{"url":"https://192.0.2.1/a b"}"#.into(),
        r#"{"url":"https://192.0.2.1/","pin":"abcd"}"#.into(),
        r#"{"url":"https://192.0.2.1/","extra":1}"#.into(),
    ] {
        assert!(OtaRequest::parse(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn tls_probe_requests() {
    let mut r = boot(None);
    setup(&mut r);
    let body = br#"{"url":"https://192.0.2.10:8443/health","count":3}"#;
    assert_eq!(call(&mut r, "POST", "tls-probe", body, EDIT, false).status, 403);
    let queued = call(&mut r, "POST", "tls-probe", body, ADMIN, false);
    assert_eq!(queued.status, 202);
    assert_eq!(
        queued.action,
        Action::TlsProbe(TlsProbe {
            host: "192.0.2.10".into(),
            port: 8443,
            path: "/health".into(),
            pin: None,
            count: 3,
        })
    );
    let pinned =
        TlsProbe::parse(format!(r#"{{"url":"https://device.example.net","pin":"{}"}}"#, "ab".repeat(32)).as_bytes());
    assert_eq!(
        pinned.ok(),
        Some(TlsProbe {
            host: "device.example.net".into(),
            port: 443,
            path: "/".into(),
            pin: Some([0xab; 32]),
            count: 1,
        })
    );
    for bad in [
        r#"{"url":"http://192.0.2.1/"}"#,
        r#"{"url":"https://user@192.0.2.1/"}"#,
        r#"{"url":"https://192.0.2.1:0/"}"#,
        r#"{"url":"https://192.0.2.1:99999/"}"#,
        r#"{"url":"https://:443/"}"#,
        r#"{"url":"https://192.0.2.1/a b"}"#,
        r#"{"url":"https://192.0.2.1/","pin":"abcd"}"#,
        r#"{"url":"https://192.0.2.1/","count":0}"#,
        r#"{"url":"https://192.0.2.1/","count":101}"#,
        r#"{"url":"https://192.0.2.1/","extra":1}"#,
    ] {
        assert!(TlsProbe::parse(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn radio_test_requests() {
    use radio::RadioTest;
    let mut r = boot(None);
    setup(&mut r);
    call(&mut r, "PUT", "radio", br#"{"enabled":true}"#, ADMIN, false);
    let body = br#"{"sizes":[32,128],"count":5,"power_dbm":3}"#;
    assert_eq!(call(&mut r, "POST", "radio-test", body, EDIT, false).status, 403);
    let queued = call(&mut r, "POST", "radio-test", body, ADMIN, false);
    assert_eq!(queued.status, 202);
    assert_eq!(
        queued.action,
        Action::RadioTest(RadioTest::Send {
            sizes: vec![32, 128],
            count: 5,
            power_dbm: 3,
        })
    );
    assert_eq!(
        RadioTest::parse(br#"{"respond":true}"#).ok(),
        Some(RadioTest::Respond {
            on: true,
            power_dbm: 22,
        })
    );
    assert_eq!(RadioTest::parse(br#"{"restart":true}"#).ok(), Some(RadioTest::Restart));
    for bad in [
        r#"{}"#,
        r#"{"respond":true,"sizes":[32]}"#,
        r#"{"respond":true,"count":3}"#,
        r#"{"restart":true,"respond":true}"#,
        r#"{"restart":false}"#,
        r#"{"respond":true,"power_dbm":23}"#,
        r#"{"sizes":[]}"#,
        r#"{"sizes":[14]}"#,
        r#"{"sizes":[256]}"#,
        r#"{"sizes":[32],"count":0}"#,
        r#"{"sizes":[32],"count":101}"#,
        r#"{"sizes":[32],"power_dbm":-11}"#,
    ] {
        assert!(RadioTest::parse(bad.as_bytes()).is_err(), "{bad}");
    }
}

#[test]
fn wifi_power_drops_near_the_access_point() {
    // From far away to right beside it and back; 0 means not measured.
    let levels = [0, -70, -45, -40, -39, -27, -45, -49, -50, -45];
    let mut now = 80;
    let powers = levels.map(|rssi| {
        now = wifi_power(rssi, now);
        now / 4
    });
    assert_eq!(powers, [20, 20, 20, 20, 11, 11, 11, 11, 20, 20]);
}

#[test]
fn radio_airtime_and_test_packets() {
    use radio::{Signal, TestPacket, airtime_us};
    // (16 + 4.25 + 8 + ceil((8 * 32 + 12) / 32) * 8) symbols of 4.096 ms.
    assert_eq!(airtime_us(32), 410_624);
    assert_eq!(airtime_us(255), 2_245_632);

    let question = TestPacket {
        from: [1, 2, 3],
        run: 0xbeef,
        sequence: 7,
        answer: None,
    };
    let answer = TestPacket {
        answer: Some(Signal {
            rssi_dbm: -103,
            snr_quarters: -21,
        }),
        ..question
    };
    for packet in [question, answer] {
        for len in [TestPacket::LEN, 32, 255] {
            let bytes = packet.encode(len);
            assert_eq!(bytes.len(), len);
            assert_eq!(TestPacket::decode(&bytes), Some(packet));
        }
    }
    let mut broken = question.encode(64);
    broken[40] ^= 1;
    assert_eq!(TestPacket::decode(&broken), None);
    assert_eq!(TestPacket::decode(&broken[..10]), None);
}

mod enrollment {
    use super::*;
    use crate::managed::{Mode, Outcome, Task};
    use hopaganda_proto::managed::{EnrollmentRequest, decode};

    pub(super) const URL: &str = r#"{"url":"https://device.example.net:8443"}"#;
    const CERT: [u8; 32] = [7; 32];
    const TOKEN: &str = "vsXM09rh6O_2_QQLEhkgJy41PENKUVhfZm10e4KJkJc";

    fn answer(status: u16, body: &str) -> Outcome {
        Outcome::Answer {
            cert: CERT,
            status,
            body: body.as_bytes().to_vec(),
            retry_after_s: None,
        }
    }

    fn credentials(relay: &str) -> String {
        json!({"relay":relay,"device_token":TOKEN,"mqtt":{"uri":"mqtts://mqtt.example.net:8883","client_id":relay,
            "username":relay,"password":"-gEIDxYdJCsyOUBHTlVcY2pxeH-GjZSboqmwt77FzNM","root":"hopaganda/v1",
            "ca":"-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"}})
        .to_string()
    }

    fn started() -> Relay<Memory> {
        let mut r = boot(None);
        setup(&mut r);
        let started = call(&mut r, "POST", "managed/enroll", URL.as_bytes(), ADMIN, false);
        assert_eq!(started.status, 200);
        assert_eq!(started.action, Action::Enroll);
        r
    }

    /// Run the attempt to `Managed`, checking each request on the way.
    pub(super) fn enroll(r: &mut Relay<Memory>) {
        let next = r.enrollment_next(42).unwrap();
        let Task::Request { body } = &next.task else {
            panic!("expected the enrollment request")
        };
        assert_eq!(
            (next.host.as_str(), next.port, next.pin, next.secret.as_deref()),
            ("device.example.net", 8443, None, None)
        );
        let request: EnrollmentRequest = decode(body).unwrap();
        assert_eq!(request.relay, ID);
        assert_eq!(request.capabilities, ["managed-v1"]);
        assert_eq!(request.import.wifi[0].ssid, "fictional");
        assert!(request.import.admin_token.is_some());
        let page: Value = serde_json::from_slice(&call(r, "GET", "managed", b"", ADMIN, false).body).unwrap();
        assert_eq!(page["enrollment"]["code"].as_str(), Some(request.code.as_str()));
        assert_eq!(page["mode"], "pending");

        r.enrollment_outcome(answer(202, r#"{"state":"pending","expires_ms":1797725700000}"#), 43);
        let next = r.enrollment_next(43).unwrap();
        assert_eq!((next.task, next.wait_s, next.pin), (Task::Poll, 5, Some(CERT)));
        assert_eq!(next.secret.as_deref(), Some(request.session.as_str()));

        r.enrollment_outcome(answer(200, r#"{"state":"approved"}"#), 48);
        assert_eq!(r.enrollment_next(48).unwrap().task, Task::Collect);
        r.enrollment_outcome(answer(200, &credentials("001122334455")), 49);
        let Task::Test(mqtt) = r.enrollment_next(49).unwrap().task else {
            panic!("expected the broker test")
        };
        assert_eq!(mqtt.client_id, "001122334455");
        r.enrollment_outcome(Outcome::Broker(Ok(())), 50);
        let next = r.enrollment_next(50).unwrap();
        assert_eq!((next.task, next.secret.as_deref()), (Task::Confirm, Some(TOKEN)));
        r.enrollment_outcome(answer(204, ""), 51);
        assert!(r.enrollment_next(51).is_none());
        assert_eq!(r.mode(), Mode::Managed);
    }

    #[test]
    fn managed_relays_send_each_settled_backup_once() {
        let mut r = started();
        assert!(
            r.backup_due(0).is_none() && r.backup_due(500).is_none(),
            "not before enrollment"
        );
        enroll(&mut r);
        // The archive must stay unchanged for a minute.
        assert!(r.backup_due(60).is_none() && r.backup_due(119).is_none());
        let up = r.backup_due(120).unwrap();
        assert_eq!(
            (up.to.host.as_str(), up.to.port, up.to.pin, up.to.token.as_str()),
            ("device.example.net", 8443, CERT, TOKEN)
        );
        assert_eq!(up.digest, r.store.digest(&up.bytes).unwrap());
        let archive: Value = serde_json::from_slice(&up.bytes).unwrap();
        assert_eq!(archive["state"]["device"], "001122334455");
        let header = up.content_digest();
        assert!(header.starts_with("sha-256=:") && header.ends_with("=:") && header.len() == 54);

        // Failures back off; Retry-After is honoured.
        let failed = r.backup_answer(
            &up,
            Outcome::Unreachable {
                cert: None,
                reason: "timeout".into(),
            },
            120,
        );
        assert_eq!(failed, "timeout; trying again in 5 s");
        assert!(r.backup_due(124).is_none());
        let up = r.backup_due(125).unwrap();
        let busy = Outcome::Answer {
            cert: CERT,
            status: 503,
            body: br#"{"error":"unavailable"}"#.to_vec(),
            retry_after_s: Some(90),
        };
        assert!(
            r.backup_answer(&up, busy, 125)
                .starts_with("Politburo answered 503 (unavailable)")
        );
        assert!(r.backup_due(214).is_none());
        let up = r.backup_due(215).unwrap();
        assert!(
            r.backup_answer(&up, answer(201, ""), 215)
                .starts_with("Politburo stored the backup")
        );
        assert_eq!(r.store.uploaded, Some(up.digest));
        assert!(r.backup_due(1000).is_none());
        let page: Value = serde_json::from_slice(&call(&mut r, "GET", "managed", b"", ADMIN, false).body).unwrap();
        assert_eq!(page["backup"]["held"], true);

        // The acknowledgement survives a restart.
        let store = Memory {
            displays: r.store.displays.clone(),
            uploaded: r.store.uploaded,
            ..Memory::default()
        };
        let mut again = Relay::open(ID, store, Some(&r.store.bytes)).unwrap();
        assert!(again.backup_due(0).is_none() && again.backup_due(100).is_none());

        // A change goes once it settles; an archive Politburo refuses waits for the next change.
        let m = r.state.managed.as_mut().unwrap();
        m.heartbeat_s = Some(30);
        assert!(r.backup_due(1000).is_none());
        let up = r.backup_due(1060).unwrap();
        assert!(
            r.backup_answer(&up, answer(200, ""), 1060)
                .starts_with("Politburo already held")
        );
        r.state.managed.as_mut().unwrap().heartbeat_s = Some(45);
        assert!(r.backup_due(2000).is_none());
        let up = r.backup_due(2060).unwrap();
        let refused = r.backup_answer(&up, answer(422, r#"{"error":"identity_mismatch"}"#), 2060);
        assert!(
            refused.contains("refused the backup (422 identity_mismatch)"),
            "{refused}"
        );
        assert!(r.backup_due(5000).is_none());
        r.state.managed.as_mut().unwrap().heartbeat_s = Some(50);
        r.backup_due(5000);
        assert!(r.backup_due(5060).is_some());
    }

    #[test]
    fn enrolls_locks_and_decommissions() {
        let mut r = started();
        assert_eq!(r.mode(), Mode::Pending);
        // Local authority stays while pending.
        assert_eq!(call(&mut r, "PUT", "content", A, EDIT, false).status, 201);
        enroll(&mut r);
        assert_eq!(
            r.managed_broker().map(|m| m.uri.as_str()),
            Some("mqtts://mqtt.example.net:8883")
        );

        // The record carries it through a restart.
        let mut r = Relay::open(ID, Memory::default(), Some(&r.store.bytes)).unwrap();
        assert_eq!(r.mode(), Mode::Managed);
        let page: Value = serde_json::from_slice(&call(&mut r, "GET", "managed", b"", ADMIN, false).body).unwrap();
        assert_eq!(page["fingerprint"], "07".repeat(32));
        assert_eq!(page["url"], "https://device.example.net:8443");
        let status: Value = serde_json::from_slice(&call(&mut r, "GET", "status", b"", "", false).body).unwrap();
        assert_eq!(status["mode"], "managed");

        // Politburo owns content, settings and the standalone topics.
        assert_eq!(call(&mut r, "PUT", "content", B, ADMIN, false).status, 409);
        assert_eq!(call(&mut r, "POST", "content/blank", b"", ADMIN, false).status, 409);
        assert_eq!(config(&mut r, json!({"hostname":"lobby"})).status, 409);
        assert_eq!(r.mqtt(TOPIC, b"x", false, 60, None), Err(Error::Managed));
        assert_eq!(
            call(&mut r, "POST", "managed/enroll", URL.as_bytes(), ADMIN, false).status,
            409
        );
        // Emergency Wi-Fi repair from the recovery AP is allowed, and nothing else there.
        let repair = br#"{"profiles":[{"ssid":"repaired","password":"wifi-secret-2"}]}"#;
        assert_eq!(call(&mut r, "PUT", "settings", repair, ADMIN, false).status, 409);
        assert_eq!(call(&mut r, "PUT", "settings", repair, ADMIN, true).status, 200);
        assert_eq!(
            call(&mut r, "PUT", "settings", br#"{"hostname":"lobby"}"#, ADMIN, true).status,
            409
        );

        // Decommissioning needs the relay ID typed, keeps content and drops the credentials.
        let wrong = br#"{"confirm":"0a1b2c3d4e5f"}"#;
        assert_eq!(
            call(&mut r, "POST", "managed/decommission", wrong, ADMIN, false).status,
            422
        );
        let confirm = br#"{"confirm":"001122334455"}"#;
        let done = call(&mut r, "POST", "managed/decommission", confirm, ADMIN, false);
        assert_eq!((done.status, done.action), (200, Action::Broker));
        assert_eq!(r.mode(), Mode::Decommissioned);
        assert!(r.managed_broker().is_none());
        assert!(!String::from_utf8_lossy(&r.store.bytes).contains(TOKEN));
        let page: Value = serde_json::from_slice(&call(&mut r, "GET", "managed", b"", ADMIN, false).body).unwrap();
        assert_eq!(
            (&page["mode"], &page["fingerprint"]),
            (&json!("decommissioned"), &Value::Null)
        );
        assert_eq!(call(&mut r, "PUT", "content", B, ADMIN, false).status, 200);
    }

    /// A central settings record for relay `relay`.
    fn central_config(relay: &str, revision: u64, ssid: &str, heartbeat_s: u32) -> Vec<u8> {
        json!({"v":1,"relay":relay,"revision":revision,"issued_ms":revision,
            "relay_settings":{"time_zone":"EET-2EEST,M3.5.0/3,M10.5.0/4","hostname":"relay-lobby",
                "ntp":"ntp.example.net","oled_timeout_s":300,"heartbeat_s":heartbeat_s,"telemetry_s":300,
                "wifi":[{"ssid":ssid,"password":"correct-horse-42"}]},
            "display_defaults":{"power_mode":"auto","checkin_battery_s":3600,"checkin_usb_s":300,"checkin_jitter_s":120}})
        .to_string()
        .into_bytes()
    }

    fn config_report(r: &mut Relay<Memory>) -> hopaganda_proto::managed::ConfigReported {
        decode(&r.config_reported(Some(1), None).unwrap()).unwrap()
    }

    #[test]
    fn managed_relays_check_their_revisions_once_or_hourly_while_fenced() {
        use hopaganda_proto::managed::RevisionCheck;
        let mut r = started();
        assert!(r.revision_check_due(0).is_none(), "not before enrollment");
        enroll(&mut r);
        let check = r.revision_check_due(60).unwrap();
        assert_eq!(check.to.pin, CERT);
        let sent: RevisionCheck = decode(&check.body).unwrap();
        assert_eq!((sent.content, sent.settings, sent.displays), (None, None, None));
        let failed = Outcome::Unreachable {
            cert: None,
            reason: "timeout".into(),
        };
        assert_eq!(r.revision_answer(failed, 60), "timeout; trying again in 5 s");
        assert!(r.revision_check_due(64).is_none());
        assert!(r.revision_check_due(65).is_some());
        let fenced = r.revision_answer(answer(200, r#"{"state":"fenced","server_ms":1797724900000}"#), 65);
        assert!(fenced.starts_with("fenced by Politburo"), "{fenced}");
        let page: Value = serde_json::from_slice(&call(&mut r, "GET", "managed", b"", ADMIN, false).body).unwrap();
        assert_eq!(page["standing"], "fenced");
        assert!(r.revision_check_due(65 + 3599).is_none());
        assert!(r.revision_check_due(65 + 3600).is_some());
        let current = r.revision_answer(answer(200, r#"{"state":"current","server_ms":1797724900000}"#), 3665);
        assert_eq!(current, "current with Politburo");
        assert!(r.revision_check_due(100_000).is_none(), "once per run when current");
    }

    #[test]
    fn relay_images_from_politburo_install_once_and_report_rollbacks() {
        use hopaganda_proto::managed::{PackageState, RelayStatus};
        let mut r = started();
        enroll(&mut r);
        let root = r.managed_broker().unwrap().root.clone();
        let topic = format!("{root}/relay/001122334455/config");
        let assign = |r: &mut Relay<Memory>, revision: u64, sha: u8| {
            let config = json!({"v":1,"relay":"001122334455","revision":revision,"issued_ms":revision,
                "relay_settings":{"time_zone":"","hostname":"","ntp":"","oled_timeout_s":300,"heartbeat_s":60,
                    "telemetry_s":300,"wifi":[{"ssid":"fictional","password":"wifi-secret"}],
                    "relay_firmware":{"sha256":format!("{sha:02x}").repeat(32),"bytes":3_000_000}},
                "display_defaults":{}});
            r.managed_input(&root, &topic, config.to_string().as_bytes(), 60, None)
                .unwrap();
        };
        let status = |r: &Relay<Memory>| {
            let status: RelayStatus = decode(&r.managed_status(70, None, None, None, [0; 3]).unwrap()).unwrap();
            status.relay_firmware.map(|p| (p.sha256.0[0], p.state))
        };
        assert_eq!(status(&r), None);
        assert!(r.relay_image_due(60).is_none());

        assign(&mut r, 1_797_724_860_000, 0xaa);
        assert_eq!(status(&r), Some((0xaa, PackageState::Fetching)));
        let fetch = r.relay_image_due(61).unwrap();
        assert_eq!((fetch.sha256, fetch.bytes, fetch.to.pin), ([0xaa; 32], 3_000_000, CERT));
        // A failed fetch backs off.
        let wait = r.relay_image_failed(61);
        assert!(r.relay_image_due(61 + wait - 1).is_none());
        assert!(r.relay_image_due(61 + wait).is_some());

        // Written: pending, never fetched again, restarted into once no display is connected.
        r.relay_image_written([0xaa; 32], "ota_1", 100).unwrap();
        assert_eq!(status(&r), Some((0xaa, PackageState::Pending)));
        assert!(r.relay_image_due(1000).is_none());
        assert!(!r.take_relay_image_restart(1, 101));
        assert!(r.take_relay_image_restart(0, 102));
        assert!(!r.take_relay_image_restart(0, 103));
        // After the restart it is on trial, then confirms itself.
        let mut r = Relay::open(ID, Memory::default(), Some(&r.store.bytes)).unwrap();
        r.relay_image_booted("ota_1", true, 0);
        assert_eq!(status(&r), Some((0xaa, PackageState::Pending)));
        r.relay_image_confirmed("ota_1", 9);
        assert_eq!(status(&r), Some((0xaa, PackageState::Running)));
        assert!(r.relay_image_due(100).is_none());

        // Another image that does not confirm itself: the bootloader returns to the old slot.
        assign(&mut r, 1_797_724_870_000, 0xbb);
        r.relay_image_written([0xbb; 32], "ota_0", 110).unwrap();
        let mut r = Relay::open(ID, Memory::default(), Some(&r.store.bytes)).unwrap();
        r.relay_image_booted("ota_1", false, 0);
        assert_eq!(status(&r), Some((0xbb, PackageState::RolledBack)));
        assert!(
            r.relay_image_due(100).is_none(),
            "a rolled-back image is not tried again"
        );

        // A file that is not the image named is invalid and not fetched again.
        assign(&mut r, 1_797_724_880_000, 0xcc);
        assert!(r.relay_image_due(100).is_some());
        r.relay_image_invalid([0xcc; 32], 101).unwrap();
        assert_eq!(status(&r), Some((0xcc, PackageState::Invalid)));
        assert!(r.relay_image_due(1000).is_none());
    }

    #[test]
    fn central_settings_apply_with_a_wifi_trial_and_revert() {
        use hopaganda_proto::managed::{Refusal, WifiSource};
        let mut r = started();
        enroll(&mut r);
        let root = r.managed_broker().unwrap().root.clone();
        let topic = format!("{root}/relay/001122334455/config");
        let ssids = |r: &Relay<Memory>| {
            r.state
                .settings
                .profiles
                .iter()
                .map(|p| p.ssid.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ssids(&r), ["fictional"]);
        assert_eq!(r.managed_heartbeat_s(), 60);

        // A new Wi-Fi set goes on trial against the last working one; the network change needs a restart.
        let first = central_config("001122334455", 1_797_724_800_000, "Example-Infra", 120);
        r.managed_input(&root, &topic, &first, 60, Some(1_797_724_801)).unwrap();
        assert!(r.intake.restart_wanted && r.intake.report_pending);
        let s = &r.state.settings;
        assert_eq!(
            (s.time_zone.as_str(), s.hostname.as_str(), s.ntp.as_str()),
            ("EET-2EEST,M3.5.0/3,M10.5.0/4", "relay-lobby", "ntp.example.net")
        );
        assert_eq!((s.oled_timeout, s.admin_token.is_set()), (300, false));
        let profiles = s.display.profiles.as_ref().unwrap();
        assert_eq!((profiles.len(), s.display.hostname.as_ref()), (1, None));
        assert_eq!(ssids(&r), ["Example-Infra"]);
        assert_eq!(r.managed_heartbeat_s(), 120);
        let report = config_report(&mut r);
        assert_eq!(
            (report.settings.revision, report.wifi),
            (Some(1_797_724_800_000), WifiSource::Central)
        );

        // It did not reach the broker in ten minutes: back to the last working set, reported as reverted.
        assert!(!r.wifi_revert_due(599));
        assert!(r.wifi_revert_due(600));
        assert_eq!(ssids(&r), ["fictional"]);
        assert!(!r.wifi_revert_due(700));
        assert_eq!(config_report(&mut r).wifi, WifiSource::Reverted);
        // The retained copy delivered again does not reapply it.
        r.intake.restart_wanted = false;
        r.managed_input(&root, &topic, &first, 701, None).unwrap();
        assert!(!r.intake.restart_wanted);
        assert_eq!(ssids(&r), ["fictional"]);

        // A new revision tries again; reaching the broker confirms it.
        let second = central_config("001122334455", 1_797_724_900_000, "Example-Infra", 120);
        r.managed_input(&root, &topic, &second, 702, None).unwrap();
        assert_eq!(
            (ssids(&r), config_report(&mut r).wifi),
            (vec!["Example-Infra".into()], WifiSource::Central)
        );
        r.wifi_works(710);
        assert!(!r.wifi_revert_due(1400));
        assert_eq!(ssids(&r), ["Example-Infra"]);

        // Refused: a heartbeat out of range, another relay. Acceptance stays at the second revision.
        let invalid = central_config("001122334455", 1_797_725_000_000, "Example-Infra", 5);
        assert!(r.managed_input(&root, &topic, &invalid, 720, None).is_err());
        let report = config_report(&mut r);
        assert_eq!(report.settings.revision, Some(1_797_724_900_000));
        assert_eq!(report.settings.refused.map(|r| r.reason), Some(Refusal::Invalid));
        let other = central_config("0a1b2c3d4e5f", 1_797_725_100_000, "Example-Infra", 60);
        assert!(r.managed_input(&root, &topic, &other, 721, None).is_err());
        assert_eq!(
            config_report(&mut r).settings.refused.map(|r| r.reason),
            Some(Refusal::WrongTarget)
        );

        // Local settings stay locked, but Wi-Fi repair from the recovery AP is an override until the next revision.
        assert_eq!(config(&mut r, json!({"hostname":"local"})).status, 409);
        let repair = config(
            &mut r,
            json!({"profiles":[{"ssid":"Repair","password":"repair-secret"}]}),
        );
        assert_eq!((repair.status, repair.action), (200, Action::Restart));
        assert_eq!(config_report(&mut r).wifi, WifiSource::Override);
        let third = central_config("001122334455", 1_797_725_200_000, "Example-Infra", 60);
        r.managed_input(&root, &topic, &third, 730, None).unwrap();
        assert_eq!(config_report(&mut r).wifi, WifiSource::Central);

        // Accepted settings survive a restart.
        let r = boot(Some(&r.store.bytes));
        assert_eq!(
            (r.state.settings.hostname.as_str(), r.managed_heartbeat_s()),
            ("relay-lobby", 60)
        );
    }

    #[test]
    fn managed_session_topics_and_status() {
        let mut r = started();
        assert_eq!(
            r.managed_input("hopaganda/v1", "hopaganda/v1/relay/001122334455/config", b"{}", 1, None),
            Err(Error::Target)
        );
        enroll(&mut r);
        let root = r.managed_broker().unwrap().root.clone();
        assert_eq!(
            r.managed_topics(&root),
            ["set", "config", "displays", "command"].map(|s| format!("hopaganda/v1/relay/001122334455/{s}"))
        );
        assert!(
            r.managed_input(&root, "hopaganda/v1/relay/001122334455/config", b"", 52, None)
                .is_ok()
        );
        assert_eq!(
            r.managed_input(&root, "hopaganda/v1/relay/001122334455/set/json", b"x", 52, None),
            Err(Error::Target)
        );
        assert_eq!(
            r.managed_input(&root, "hopaganda/v1/relay/0a1b2c3d4e5f/config", b"x", 52, None),
            Err(Error::Target)
        );

        r.build = Some("1a2b3c4d".into());
        let status: hopaganda_proto::managed::RelayStatus = decode(
            &r.managed_status(
                86_400,
                Some(1_797_724_805_000),
                Some(-61),
                Some(std::net::Ipv4Addr::new(192, 0, 2, 10)),
                [61_234, 48_100, 7_340_032],
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            (status.relay, status.mode, status.uptime_s),
            (ID, Mode::Managed, 86_400)
        );
        assert_eq!(status.address, Some(std::net::Ipv4Addr::new(192, 0, 2, 10)));
        assert_eq!(status.build.as_deref(), Some("1a2b3c4d"));
        assert_eq!(
            (status.rssi_dbm, status.heap_min, status.displays),
            (Some(-61), Some(48_100), 0)
        );
        assert_eq!(status.firmware, crate::VERSION);
    }

    #[test]
    fn the_oled_shows_the_code_and_progress() {
        let fits = |s: &str| s.lines().count() <= 8 && s.lines().all(|l| l.chars().count() <= 20);
        let mut r = started();
        let page: Value = serde_json::from_slice(&call(&mut r, "GET", "managed", b"", ADMIN, false).body).unwrap();
        let code = page["enrollment"]["code"].as_str().unwrap().to_string();
        let screen = r.enrollment_screen("334455", 42).unwrap();
        assert!(fits(&screen) && screen.contains(&format!("Code {code}")), "{screen}");
        r.enrollment_next(42).unwrap();
        r.enrollment_outcome(answer(202, r#"{"state":"pending"}"#), 43);
        let screen = r.enrollment_screen("334455", 43).unwrap();
        assert!(
            fits(&screen) && screen.contains(&code) && screen.contains("approve"),
            "{screen}"
        );

        r.enrollment_next(43).unwrap();
        r.enrollment_outcome(answer(403, r#"{"error":"enrollment_closed"}"#), 48);
        let screen = r.enrollment_screen("334455", 48).unwrap();
        assert!(fits(&screen) && !screen.contains(&code), "{screen}");
        assert!(screen.contains("enrollment is closed\nin Politburo"), "{screen}");
        assert!(r.enrollment_screen("334455", 348).is_none());

        let mut r = started();
        enroll(&mut r);
        assert!(r.enrollment_screen("334455", 400).is_none());
    }

    #[test]
    fn a_changed_certificate_or_refusal_ends_the_attempt() {
        let mut r = started();
        r.enrollment_next(42).unwrap();
        r.enrollment_outcome(answer(202, r#"{"state":"pending"}"#), 43);
        r.enrollment_next(43).unwrap();
        let other = Outcome::Answer {
            cert: [8; 32],
            status: 200,
            body: br#"{"state":"approved"}"#.to_vec(),
            retry_after_s: None,
        };
        r.enrollment_outcome(other, 48);
        assert!(r.enrollment_next(48).is_none());
        assert_eq!(r.mode(), Mode::Standalone);
        let page: Value = serde_json::from_slice(&call(&mut r, "GET", "managed", b"", ADMIN, false).body).unwrap();
        assert_eq!(page["enrollment"]["reason"], "the device certificate changed");

        for (status, body, reason) in [
            (
                403,
                r#"{"error":"enrollment_closed"}"#,
                "enrollment is closed in Politburo",
            ),
            (409, r#"{"error":"already_active"}"#, "this relay is already enrolled"),
            (202, r#"{"state":"rejected"}"#, "rejected by the despot"),
        ] {
            let mut r = started();
            r.enrollment_next(42).unwrap();
            r.enrollment_outcome(answer(status, body), 43);
            assert!(r.enrollment_next(43).is_none());
            let page: Value = serde_json::from_slice(&call(&mut r, "GET", "managed", b"", ADMIN, false).body).unwrap();
            assert_eq!(page["enrollment"]["reason"], reason);
        }

        // Credentials for another relay are refused.
        let mut r = started();
        r.enrollment_next(42).unwrap();
        r.enrollment_outcome(answer(200, r#"{"state":"approved"}"#), 43);
        r.enrollment_next(43).unwrap();
        r.enrollment_outcome(answer(200, &credentials("0a1b2c3d4e5f")), 44);
        assert!(r.enrollment_next(44).is_none());
        assert_eq!(r.mode(), Mode::Standalone);
    }

    #[test]
    fn outages_retry_with_backoff_until_expiry() {
        let mut r = started();
        r.enrollment_next(42).unwrap();
        let busy = Outcome::Answer {
            cert: CERT,
            status: 503,
            body: br#"{"error":"unavailable"}"#.to_vec(),
            retry_after_s: Some(30),
        };
        assert_eq!(r.enrollment_outcome(busy, 43), Some(30));
        let mut waits = Vec::new();
        for _ in 0..8 {
            let next = r.enrollment_next(44).unwrap();
            assert!(matches!(next.task, Task::Request { .. }));
            waits.push(next.wait_s);
            r.enrollment_outcome(
                Outcome::Unreachable {
                    cert: None,
                    reason: "timeout".into(),
                },
                44,
            );
        }
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300]);
        // Cancelled from the page.
        call(&mut r, "POST", "managed/cancel", b"", ADMIN, false);
        assert!(r.enrollment_next(45).is_none());

        let mut r = started();
        r.enrollment_next(42).unwrap();
        assert!(r.enrollment_next(42 + 30 * 60 + 1).is_none());
        assert_eq!(r.mode(), Mode::Standalone);

        // Only an HTTPS device URL with its port.
        let mut r = boot(None);
        setup(&mut r);
        for url in [
            "http://device.example.net:8443",
            "https://device.example.net",
            "https://:8443",
            "https://a b:1",
        ] {
            let body = json!({ "url": url }).to_string();
            assert_eq!(
                call(&mut r, "POST", "managed/enroll", body.as_bytes(), ADMIN, false).status,
                422,
                "{url}"
            );
        }
        assert_eq!(
            call(&mut r, "POST", "managed/enroll", URL.as_bytes(), EDIT, false).status,
            403
        );
    }
}

mod lora_link {
    use super::*;
    use crate::{
        lora::{Bridge, Clock, End, Heard, LinkConfig, MAX_PIECE, MAX_REMOTES, Outgoing, Remote, Schedule, Step},
        radio::{MAX_PACKET, Signal},
    };

    const BRIDGE: DeviceId = DeviceId([2, 0, 0, 0, 0, 1]);
    const REMOTE: DeviceId = DeviceId([2, 0, 0, 0, 0, 2]);
    const HEARD: Signal = Signal {
        rssi_dbm: -90,
        snr_quarters: 20,
    };

    fn link(role: &str, peer: DeviceId, key: &str) -> LinkConfig {
        let body = json!({"role":role,"key":key.repeat(32)});
        LinkConfig::parse(peer, body.to_string().as_bytes()).unwrap()
    }

    /// Two relays, the air between them and everything ever sent. Chance is a fixed sequence.
    struct World {
        bridge: Bridge,
        remote: Remote,
        held: [u8; 8],
        stored: Vec<Vec<u8>>,
        accept: bool,
        loss_percent: u32,
        chance: u32,
        sent: Vec<Vec<u8>>,
        /// Restart the remote relay when this many packets have been sent.
        restart_at: Option<usize>,
        nonce: u8,
        /// The bridge's clock.
        clock: Option<Clock>,
    }

    impl World {
        fn new(loss_percent: u32) -> Self {
            World {
                bridge: Bridge::new(BRIDGE, &link("bridge", REMOTE, "a7")).unwrap(),
                remote: Remote::new(REMOTE, &link("remote", BRIDGE, "a7")).unwrap(),
                held: [0; 8],
                stored: Vec::new(),
                accept: true,
                loss_percent,
                chance: 1,
                sent: Vec::new(),
                restart_at: None,
                nonce: 0,
                clock: None,
            }
        }

        fn arrives(&mut self, packet: &[u8]) -> bool {
            assert!(packet.len() <= MAX_PACKET);
            self.sent.push(packet.to_vec());
            self.chance = self.chance.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (self.chance >> 16) % 100 >= self.loss_percent
        }

        fn random(&mut self) -> [u8; 8] {
            self.nonce += 1;
            [self.nonce; 8]
        }

        /// The remote relay hears a packet; its answer, if that arrives.
        fn deliver(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
            let nonce = self.random();
            let answer = match self.remote.packet(packet, HEARD, self.held, nonce) {
                Heard::Nothing => None,
                Heard::Answer(answer) => Some(answer),
                Heard::Content(record) => {
                    if self.accept {
                        self.held = digest(&record);
                    }
                    self.stored.push(record);
                    self.remote.stored(self.accept, HEARD)
                }
            }?;
            self.arrives(&answer).then_some(answer)
        }

        fn sync(&mut self, record: &[u8]) -> End {
            let nonce = self.random();
            let outgoing = Outgoing {
                record: record.to_vec(),
                digest: digest(record),
            };
            self.bridge.begin(outgoing, nonce);
            let mut answer = None;
            for _ in 0..2000 {
                match self.bridge.step(self.clock) {
                    Step::Done(end) => return end,
                    Step::Send(packet) => {
                        if self.restart_at.is_some_and(|at| self.sent.len() >= at) {
                            self.restart_at = None;
                            self.remote = Remote::new(REMOTE, &link("remote", BRIDGE, "a7")).unwrap();
                        }
                        answer = None;
                        if self.arrives(&packet) {
                            answer = self.deliver(&packet);
                        }
                    }
                    Step::Listen(ms) => {
                        assert!((400..5000).contains(&ms), "{ms}");
                        if !answer.take().is_some_and(|a| self.bridge.packet(&a)) {
                            self.bridge.timeout();
                        }
                    }
                }
            }
            panic!("The exchange never ends");
        }
    }

    fn digest(record: &[u8]) -> [u8; 8] {
        let mut h = DefaultHasher::new();
        record.hash(&mut h);
        h.finish().to_le_bytes()
    }

    fn record(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 + i / 256) as u8).collect()
    }

    #[test]
    fn content_of_any_size_arrives_once() {
        for len in [1, 100, MAX_PIECE, MAX_PIECE + 1, 1000, 4096] {
            let mut w = World::new(0);
            assert_eq!(w.sync(&record(len)), End::Stored);
            assert_eq!(w.stored, [record(len)]);
            // Handshake and check, both answered, then the pieces with one answer.
            assert_eq!(w.sent.len(), 4 + len.div_ceil(MAX_PIECE) + 1);
            assert_eq!(w.bridge.heard, Some(HEARD));
            assert_eq!((w.bridge.repeats, w.bridge.handshakes), (0, 1));
            // Nothing new: one question and one answer.
            let before = w.sent.len();
            assert_eq!(w.sync(&record(len)), End::Same);
            assert_eq!(w.sent.len(), before + 2);
            assert_eq!(w.stored.len(), 1);
        }
    }

    #[test]
    fn lost_packets_are_repeated_and_nothing_is_stored_twice() {
        let (mut ends, mut done) = ([0; 4], 0);
        for seed in 0..200 {
            let mut w = World::new(30);
            w.chance = seed;
            let end = w.sync(&record(2000));
            ends[end as usize] += 1;
            assert!(w.stored.len() <= 1, "stored twice");
            if end == End::Stored {
                done += 1;
                assert_eq!(w.stored, [record(2000)]);
            }
            // Whatever happened, the next exchanges on a clear link set it right without storing again.
            w.loss_percent = 0;
            assert!(matches!(w.sync(&record(2000)), End::Same | End::Stored));
            assert_eq!(w.stored, [record(2000)]);
        }
        assert!(done >= 180, "{done} {ends:?}");
    }

    #[test]
    fn a_restarted_remote_relay_gets_a_new_session() {
        for restart_at in 0..14 {
            let mut w = World::new(0);
            w.restart_at = Some(restart_at);
            assert_eq!(w.sync(&record(1500)), End::Stored, "{restart_at}");
            assert_eq!(w.stored.last(), Some(&record(1500)));
        }
        let mut w = World::new(0);
        assert_eq!(w.sync(&record(50)), End::Stored);
        w.remote = Remote::new(REMOTE, &link("remote", BRIDGE, "a7")).unwrap();
        assert_eq!(w.sync(&record(50)), End::Same);
        assert_eq!(w.bridge.handshakes, 2);
    }

    #[test]
    fn replayed_and_altered_packets_do_nothing() {
        let mut w = World::new(0);
        assert_eq!(w.sync(&record(600)), End::Stored);
        let recorded = w.sent.clone();
        for packet in &recorded {
            let nonce = w.random();
            match w.remote.packet(packet, HEARD, w.held, nonce) {
                // A replayed hello is answered, with a nonce of its own, and changes nothing.
                Heard::Answer(answer) => assert_eq!((packet[0], answer[0]), (0xa1, 0xa2)),
                other => assert_eq!(other, Heard::Nothing),
            }
            assert!(!w.bridge.packet(packet));
        }
        // The session is still good after all that.
        let before = w.sent.len();
        assert_eq!(w.sync(&record(600)), End::Same);
        assert_eq!(w.sent.len(), before + 2);

        // Any flipped bit of a fresh packet, and any packet cut short.
        let mut w = World::new(0);
        w.sync(&record(10));
        w.bridge.begin(
            Outgoing {
                record: record(20),
                digest: digest(&record(20)),
            },
            [9; 8],
        );
        let Step::Send(packet) = w.bridge.step(None) else {
            panic!("no packet");
        };
        for bit in 0..packet.len() * 8 {
            let mut altered = packet.clone();
            altered[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(w.remote.packet(&altered, HEARD, w.held, [1; 8]), Heard::Nothing);
        }
        for len in 0..packet.len() {
            assert_eq!(w.remote.packet(&packet[..len], HEARD, w.held, [1; 8]), Heard::Nothing);
        }
        assert!(matches!(
            w.remote.packet(&packet, HEARD, w.held, [1; 8]),
            Heard::Answer(_)
        ));
    }

    #[test]
    fn the_bridge_sends_its_clock_with_every_check() {
        let mut w = World::new(0);
        // A bridge that does not know the time says nothing about it.
        assert_eq!(w.sync(&record(300)), End::Stored);
        assert_eq!(w.remote.clock.take(), None);
        for (utc_ms, offset_min) in [(1_798_021_238_456, 120), (1_798_021_538_999, -570)] {
            w.clock = Some(Clock { utc_ms, offset_min });
            assert_eq!(w.sync(&record(300)), End::Same);
            let clock = w.remote.clock.take().unwrap();
            // It is the time of arrival: the packet takes a third of a second.
            assert_eq!(clock.offset_min, offset_min);
            assert!((300..500).contains(&(clock.utc_ms - utc_ms)), "{clock:?}");
        }
        // Without a time zone of its own a relay takes the bridge's offset, for itself and its displays.
        let mut r = Relay::open(REMOTE, Memory::default(), None).unwrap();
        setup(&mut r);
        assert_eq!(r.offset_min(1_798_021_238_456), 0);
        r.bridge_offset_min = 120;
        assert_eq!(r.offset_min(1_798_021_238_456), 120);
        call(&mut r, "PUT", "settings", br#"{"time_zone":"EST5"}"#, ADMIN, false);
        assert_eq!(r.offset_min(1_798_021_238_456), -300);
    }

    #[test]
    fn another_key_or_relay_gets_no_answer() {
        let mut w = World::new(0);
        w.remote = Remote::new(REMOTE, &link("remote", BRIDGE, "a8")).unwrap();
        assert_eq!(w.sync(&record(10)), End::NoAnswer);
        assert_eq!(w.sent.len(), 5);
        w.remote = Remote::new(DeviceId([2, 0, 0, 0, 0, 3]), &link("remote", BRIDGE, "a7")).unwrap();
        assert_eq!(w.sync(&record(10)), End::NoAnswer);
        assert!(w.stored.is_empty());
    }

    #[test]
    fn a_refusal_is_reported() {
        let mut w = World::new(0);
        w.accept = false;
        assert_eq!(w.sync(&record(300)), End::Refused);
    }

    #[test]
    fn content_leaves_nothing_readable_on_air() {
        let mut w = World::new(0);
        let text = b"guest network passphrase".repeat(20);
        assert_eq!(w.sync(&text), End::Stored);
        for packet in &w.sent {
            assert!(!packet.windows(8).any(|part| text.windows(8).any(|t| t == part)));
        }
    }

    #[test]
    fn relays_exchange_their_content() {
        let mut bridge = Relay::open(BRIDGE, Memory::default(), None).unwrap();
        let mut remote = Relay::open(REMOTE, Memory::default(), None).unwrap();
        assert!(bridge.radio_content(REMOTE).is_none());
        let body = json!({"template_id":1,"template_revision":1,"values":{"text":"Hello over the air"}}).to_string();
        assert_eq!(
            call(&mut bridge, "PUT", "content", body.as_bytes(), "", false).status,
            201
        );
        let outgoing = bridge.radio_content(REMOTE).unwrap();
        assert_ne!(outgoing.digest, remote.radio_digest());
        remote.accept_radio_content(&outgoing.record, 5).unwrap();
        assert_eq!(outgoing.digest, remote.radio_digest());
        assert_eq!(remote.state.directive, bridge.state.directive);
        // Again changes nothing; a record for another relay is refused.
        let writes = remote.store.writes;
        remote.accept_radio_content(&outgoing.record, 6).unwrap();
        assert_eq!(remote.store.writes, writes);
        assert_eq!(bridge.accept_radio_content(&outgoing.record, 7), Err(Error::Target));
        assert!(remote.accept_radio_content(&outgoing.record[..5], 8).is_err());
    }

    #[test]
    fn content_is_compressed_when_that_helps() {
        let mut bridge = Relay::open(BRIDGE, Memory::default(), None).unwrap();
        let mut remote = Relay::open(REMOTE, Memory::default(), None).unwrap();
        // 120 different characters, three bytes each, leave little to compress; a repeated notice a lot.
        let varied: String = (0..120u32).filter_map(|i| char::from_u32(0x4e00 + i * 97)).collect();
        for (text, most) in [("x".into(), 30), (varied, 390), ("Closed today. ".repeat(250), 80)] {
            let body = json!({"template_id":1,"template_revision":1,"values":{"text":text}}).to_string();
            call(&mut bridge, "PUT", "content", body.as_bytes(), "", false);
            let outgoing = bridge.radio_content(REMOTE).unwrap();
            assert!(outgoing.record.len() <= most, "{}", outgoing.record.len());
            remote.accept_radio_content(&outgoing.record, 5).unwrap();
            assert_eq!(remote.state.directive, bridge.state.directive);
        }
        // Nothing larger than a record comes out, and nonsense is refused.
        let bomb = [
            &[1],
            miniz_oxide::deflate::compress_to_vec(&[b'a'; 100_000], 9).as_slice(),
        ]
        .concat();
        for bad in [bomb.as_slice(), &[], &[1], &[1, 0xff, 0xff], &[2, 1, 2]] {
            assert_eq!(remote.accept_radio_content(bad, 6), Err(Error::Malformed));
        }
    }

    #[test]
    fn the_radio_is_off_until_the_administrator_turns_it_on() {
        let mut r = Relay::open(BRIDGE, Memory::default(), None).unwrap();
        setup(&mut r);
        assert!(!r.radio_enabled());
        let link = json!({"role":"bridge","key":"5c".repeat(32)}).to_string();
        let pairing = format!("radio-links/{REMOTE}");
        let test = br#"{"sizes":[32]}"#.as_slice();
        // Nothing that could make it send gets through while it is off.
        for (method, path, body) in [
            ("PUT", pairing.as_str(), link.as_bytes()),
            ("POST", "radio-test", test),
            ("POST", "radio-test", br#"{"respond":true}"#),
            ("POST", "radio-test", br#"{"restart":true}"#),
        ] {
            let refused = call(&mut r, method, path, body, ADMIN, false);
            assert_eq!(refused.status, 409, "{path}");
            assert!(matches!(refused.action, Action::None));
        }
        assert!(r.radio_links().is_empty());
        let on = br#"{"enabled":true}"#;
        for token in ["", EDIT] {
            assert!(call(&mut r, "PUT", "radio", on, token, false).status >= 401);
        }
        for bad in [b"{}".as_slice(), br#"{"enabled":1}"#, br#"{"enabled":true,"power":1}"#] {
            assert!(call(&mut r, "PUT", "radio", bad, ADMIN, false).status >= 400);
        }
        assert!(!r.radio_enabled());
        // The relay restarts to turn it on, once.
        assert!(matches!(
            call(&mut r, "PUT", "radio", on, ADMIN, false).action,
            Action::Restart
        ));
        assert!(matches!(
            call(&mut r, "PUT", "radio", on, ADMIN, false).action,
            Action::None
        ));
        assert!(r.radio_enabled());
        assert_eq!(call(&mut r, "PUT", &pairing, link.as_bytes(), ADMIN, false).status, 200);
        // A pairing outlives the radio being off, and can be ended then.
        let off = call(&mut r, "PUT", "radio", br#"{"enabled":false}"#, ADMIN, false);
        assert!(matches!(off.action, Action::Restart) && !r.radio_enabled() && r.radio_links().len() == 1);
        let ended = call(&mut r, "DELETE", &pairing, b"", ADMIN, false);
        assert!(ended.status == 200 && matches!(ended.action, Action::None) && r.radio_links().is_empty());
    }

    #[test]
    fn a_backup_does_not_turn_the_radio_on_elsewhere() {
        let mut r = Relay::open(BRIDGE, Memory::default(), None).unwrap();
        setup(&mut r);
        call(&mut r, "PUT", "radio", br#"{"enabled":true}"#, ADMIN, false);
        let backup = call(&mut r, "POST", "backup", b"", ADMIN, false);
        assert_eq!(backup.status, 200);
        for route in ["restore", "restore/replacement"] {
            let mut other = Relay::open(REMOTE, Memory::default(), None).unwrap();
            setup(&mut other);
            let restored = call(&mut other, "POST", route, &backup.body, ADMIN, false);
            assert_eq!(restored.status == 200, route == "restore/replacement");
            assert!(!other.radio_enabled());
        }
    }

    /// Pair with `peer`; the status and the pairings handed to the radio.
    fn pair(r: &mut Relay<Memory>, peer: DeviceId, body: &serde_json::Value) -> (u16, Option<Vec<LinkConfig>>) {
        let path = format!("radio-links/{peer}");
        let answer = call(r, "PUT", &path, body.to_string().as_bytes(), ADMIN, false);
        match answer.action {
            Action::RadioLinks(links) => (answer.status, Some(links)),
            _ => (answer.status, None),
        }
    }

    fn switched_on() -> Relay<Memory> {
        let mut r = Relay::open(BRIDGE, Memory::default(), None).unwrap();
        setup(&mut r);
        call(&mut r, "PUT", "radio", br#"{"enabled":true}"#, ADMIN, false);
        r
    }

    #[test]
    fn links_are_set_by_the_administrator_and_their_keys_never_shown() {
        let mut r = switched_on();
        let good = json!({"role":"bridge","peer":REMOTE.to_string(),"key":"5c".repeat(32),"interval_s":60});
        let path = format!("radio-links/{REMOTE}");
        for token in ["", EDIT] {
            for (method, path) in [("PUT", path.as_str()), ("DELETE", &path), ("GET", "radio-links")] {
                let body = good.to_string();
                assert!(call(&mut r, method, path, body.as_bytes(), token, false).status >= 401);
            }
        }
        let (status, links) = pair(&mut r, REMOTE, &good);
        assert!(status == 200 && links.as_ref().is_some_and(|links| links.len() == 1));
        assert!(!format!("{links:?}").contains("5c5c"));
        let shown = call(&mut r, "GET", "radio-links", b"", ADMIN, false);
        let shown = String::from_utf8(shown.body).unwrap();
        assert!(
            shown.contains(&REMOTE.to_string()) && !shown.contains("5c5c"),
            "{shown}"
        );
        let key = "5c".repeat(32);
        for bad in [
            json!({"role":"bridge","key":"5c"}),
            json!({"role":"bridge","peer":"nobody","key":key}),
            json!({"role":"bridge","peer":BRIDGE.to_string(),"key":key}),
            json!({"role":"chief","key":key}),
            json!({"role":"bridge","key":key,"power_dbm":23}),
            json!({"role":"bridge","key":key,"interval_s":1}),
            json!({"role":"bridge","key":key,"piece":239}),
        ] {
            assert!(pair(&mut r, REMOTE, &bad).0 >= 400, "{bad}");
        }
        // Not with itself, nobody or a list.
        assert_eq!(pair(&mut r, BRIDGE, &json!({"role":"bridge","key":key})).0, 422);
        for path in ["radio-links", "radio-links/nobody", "radio-links/"] {
            let body = json!({"role":"bridge","key":key}).to_string();
            assert_eq!(call(&mut r, "PUT", path, body.as_bytes(), ADMIN, false).status, 404);
        }
        assert_eq!(r.radio_links().len(), 1);
        assert_eq!(call(&mut r, "DELETE", &path, b"", ADMIN, false).status, 200);
        assert_eq!(call(&mut r, "DELETE", &path, b"", ADMIN, false).status, 404);
        assert!(r.radio_links().is_empty() && r.store.radio_links.is_none());
    }

    #[test]
    fn a_bridge_has_several_remote_relays_and_a_remote_relay_one_bridge() {
        let mut r = switched_on();
        let other = |n: usize| DeviceId([2, 0, 0, 0, 1, n as u8]);
        let body = |role: &str, key: &str| json!({"role":role,"key":key.repeat(32)});
        for n in 0..MAX_REMOTES {
            let (status, links) = pair(&mut r, other(n), &body("bridge", "5c"));
            assert_eq!((status, links.map(|links| links.len())), (200, Some(n + 1)));
        }
        // Full, but the pairing with a known relay can still change.
        assert_eq!(pair(&mut r, REMOTE, &body("bridge", "5c")).0, 409);
        assert_eq!(pair(&mut r, other(3), &body("bridge", "5d")).0, 200);
        assert_eq!(pair(&mut r, other(3), &body("remote", "5d")).0, 409);
        assert_eq!(r.radio_links().len(), MAX_REMOTES);
        for n in 0..MAX_REMOTES {
            let path = format!("radio-links/{}", other(n));
            assert_eq!(call(&mut r, "DELETE", &path, b"", ADMIN, false).status, 200);
        }
        assert_eq!(pair(&mut r, REMOTE, &body("remote", "5c")).0, 200);
        for role in ["remote", "bridge"] {
            assert_eq!(pair(&mut r, other(0), &body(role, "5c")).0, 409);
        }
        // The one pairing it has may turn around.
        assert_eq!(pair(&mut r, REMOTE, &body("bridge", "5c")).0, 200);
        // Pairings that cannot be read count as none.
        r.store.radio_links = Some(b"{}".to_vec());
        assert!(r.radio_links().is_empty());
        assert_eq!(pair(&mut r, REMOTE, &body("bridge", "5c")).0, 200);
        assert_eq!(r.radio_links().len(), 1);
    }

    /// Several remote relays on one frequency hear each other's packets; each takes only its own.
    #[test]
    fn remote_relays_do_not_disturb_each_other() {
        let mut worlds: Vec<World> = (2..6)
            .map(|n| {
                let mut w = World::new(0);
                let id = DeviceId([2, 0, 0, 0, 0, n]);
                // Even with one key for all of them.
                w.bridge = Bridge::new(BRIDGE, &link("bridge", id, "a7")).unwrap();
                w.remote = Remote::new(id, &link("remote", BRIDGE, "a7")).unwrap();
                w.nonce = n * 20;
                w
            })
            .collect();
        for round in 1..4 {
            for at in 0..worlds.len() {
                let before = worlds[at].sent.len();
                assert_eq!(worlds[at].sync(&record(round * 300)), End::Stored);
                let packets = worlds[at].sent[before..].to_vec();
                for (_, other) in worlds.iter_mut().enumerate().filter(|(n, _)| *n != at) {
                    for packet in &packets {
                        assert_eq!(other.remote.packet(packet, HEARD, other.held, [1; 8]), Heard::Nothing);
                        assert!(!other.bridge.packet(packet));
                    }
                }
            }
        }
        for w in &worlds {
            assert_eq!((w.stored.len(), w.bridge.handshakes, w.bridge.repeats), (3, 1, 0));
        }
    }

    /// A bridge with `silent` of its remote relays out of reach: how long the others wait for each new content, at
    /// most. An exchange takes 3 s, one without an answer 12 s.
    fn longest_wait(remotes: usize, silent: usize, interval_s: u32) -> (u64, Vec<u32>) {
        let mut schedules: Vec<Schedule> = (0..remotes).map(|_| Schedule::default()).collect();
        let mut tried = vec![0; remotes];
        let mut holds = vec![0; remotes];
        let (mut now, mut revision, mut changed, mut longest) = (0, 1, 0, 0);
        while now < 4 * 3_600_000 {
            if now >= changed + 600_000 {
                (revision, changed) = (revision + 1, now);
            }
            let ranks = schedules.iter().enumerate();
            let next = ranks.filter_map(|(at, s)| Some((s.rank(revision, now)?, at))).min();
            let Some((_, at)) = next else {
                now += 200;
                continue;
            };
            tried[at] += 1;
            schedules[at].begin(now);
            let end = if at < silent { End::NoAnswer } else { End::Stored };
            now += if at < silent { 12_000 } else { 3_000 };
            schedules[at].finish(end, revision, now, interval_s);
            if at >= silent && holds[at] != revision {
                holds[at] = revision;
                longest = longest.max(now - changed);
            }
        }
        assert!(holds[silent..].iter().all(|&held| held == revision));
        (longest, tried)
    }

    #[test]
    fn an_unreachable_remote_relay_does_not_hold_up_the_others() {
        // Everyone in turn.
        assert!(longest_wait(8, 0, 300).0 <= 8 * 3_000 + 3_000);
        // At worst one attempt with a silent relay is under way when the content changes, apart from the start.
        let (longest, tried) = longest_wait(8, 3, 300);
        assert!(longest <= 60_000, "{longest}");
        // The silent ones are tried again all the time, about once per interval.
        assert!(tried[..3].iter().all(|&n| (40..60).contains(&n)), "{tried:?}");
        // Even when the radio cannot keep up with the interval, nobody is left out.
        let (_, tried) = longest_wait(8, 3, 10);
        assert!(tried.iter().all(|&n| n > 100), "{tried:?}");
    }
}
