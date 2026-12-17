//! Suite `pin-readback`: after an action, the controller's lines are read back
//! and compared with what the hook said it left.
//!
//! The shape this guards: a TAC's GPIO channels go back to `ftdi_sio` as the
//! hook exits, ModemManager probes the new tty, and its `AT\r` becomes the pin
//! levels. The hook had printed every key released; the board sat in a PMIC
//! reset loop with its power key held, and `normal_boot` called the controller
//! "not_latching" and verified nothing.
//!
//! The fake controller keeps its lines in a directory and can be told to have
//! lines written behind its back after an action (`late.<kind>`), which is what
//! ModemManager did.

use conminer_core::config::Config;
use conminer_core::framer::ProfileSet;
use conminer_core::store::{IdentityKind, Registry};
use conminer_mcp::protocol::Request;
use conminer_mcp::{Context, Handler};
use serde_json::{json, Value};
use std::sync::Arc;

const AP: &str = "/dev/serial/by-id/usb-Pin_Board-if00-port0";
const CTL: &str = "/dev/serial/by-id/usb-Pin_Ctl_PIN1-if00";

/// A self-sequencing controller like a TAC: every action prints the levels it
/// left as `commanded NAME=0|1`, `boot-overrides` reads them.
const FAKE: &str = r#"#!/bin/sh
D="$FAKE_CTL_DIR"
echo "$*" >> "$D/log"
LINES="PEDL VOLUP VOLDN EUD PKEY PSHOLD"
commanded() {
  [ -f "$D/no_commanded" ] && return
  for l in $LINES; do
    if [ -f "$D/held.$l" ]; then echo "commanded $l=1"; else echo "commanded $l=0"; fi
  done
}
late() {
  # Writes that land after the hook let go of the lines: at once, or from
  # a process that outlives the hook, as ModemManager's probe does.
  [ -f "$D/late.$1" ] && for l in $(cat "$D/late.$1"); do : > "$D/held.$l"; done
  [ -f "$D/later.$1" ] && ( sleep 0.3; for l in $(cat "$D/later.$1"); do : > "$D/held.$l"; done ) >/dev/null 2>&1 &
  :
}
case "$1" in
  boot-overrides)
    for l in $LINES; do
      if [ -f "$D/unreadable.$l" ]; then echo "$l=unknown"
      elif [ -f "$D/held.$l" ]; then echo "$l=1"
      else echo "$l=0"; fi
    done
    echo "mode EDL asserts PEDL"
    echo "mode UEFI asserts VOLUP"
    echo "mode FASTBOOT asserts VOLDN"
    echo "mode EUD asserts EUD" ;;
  power)
    for l in $LINES; do rm -f "$D/held.$l"; done
    echo "  TAC FAKE $2"; echo "    pkey = 0"; echo "    TC_READY_N = 1"
    commanded; late power ;;
  mode)
    for l in $LINES; do rm -f "$D/held.$l"; done
    [ "$2" = "EUD" ] && : > "$D/held.EUD"
    commanded; late mode ;;
esac
exit 0
"#;

struct Rig {
    _dir: tempfile::TempDir,
    dir: std::path::PathBuf,
    ctl: std::path::PathBuf,
    h: Handler,
}

impl Rig {
    fn new() -> Self {
        Self::build(true, 0)
    }

    fn build(readable: bool, settle_ms: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctl = dir.path().join("ctl");
        std::fs::create_dir_all(&ctl).unwrap();
        let script = dir.path().join("fake-ctl.sh");
        std::fs::write(&script, FAKE).unwrap();
        // Through `sh`, never exec'd (ETXTBSY under parallel test threads).
        let run = format!(
            "/usr/bin/env FAKE_CTL_DIR={} /bin/sh {}",
            ctl.display(),
            script.display()
        );

        let mut cfg = Config::default();
        cfg.paths.data_dir = dir.path().to_path_buf();
        cfg.hooks.power_timeout_s = 10;
        cfg.hooks.verify_settle_s = 0;
        cfg.hooks.verify_off_watch_s = 0;
        cfg.hooks.verify_boot_watch_s = 0;
        cfg.hooks.edl_settle_s = 0;
        cfg.hooks.fastboot_settle_s = 0;
        cfg.controllers.retain(|c| c.name != "bantam");
        cfg.controllers
            .push(conminer_core::config::ControllerProfile {
                name: "fake-tac".into(),
                match_glob: "*Pin_Ctl*".into(),
                controls: "*Pin_Board*".into(),
                power: Some(format!("{run} power {{action}} --port {{controller}}")),
                boot_mode: Some(format!("{run} mode {{mode}} --port {{controller}}")),
                power_state: None,
                boot_overrides: readable
                    .then(|| format!("{run} boot-overrides --port {{controller}}")),
                boot_mode_release: None,
                flash: None,
                boot_modes: vec![
                    "EDL".into(),
                    "UEFI".into(),
                    "FASTBOOT".into(),
                    "EUD".into(),
                    "USB_OFF".into(),
                ],
                power_timeout_s: None,
                off_settle_s: 0.0,
                exclude_from_discovery: true,
                mode_enters_immediately: true,
                line_modes: vec!["USB_OFF".into()],
                fastboot_hold_ms: 10_000,
                readback_settle_ms: settle_ms,
            });

        let clock = Arc::new(conminer_core::clock::StepClock::default());
        let ctx = Context::open(cfg, Arc::new(ProfileSet::builtin().unwrap()), clock).unwrap();
        let rig = Self {
            dir: dir.path().to_path_buf(),
            _dir: dir,
            ctl,
            h: Handler::new(ctx),
        };
        let mut reg = Registry::open(&rig.dir).unwrap();
        for (path, by_path, ignored) in [
            (AP, "pci-0000:00:14.0-usb-0:6.1.1:1.0", false),
            (CTL, "pci-0000:00:14.0-usb-0:6.1.2:1.0", true),
        ] {
            let d = reg
                .upsert_device(path, Some(by_path), IdentityKind::ById, None, 0)
                .unwrap();
            reg.set_target(d.id, Some("pin")).unwrap();
            reg.set_ignored(d.id, ignored).unwrap();
            reg.set_state(d.id, "listening").unwrap();
        }
        rig.call("acquire", json!({"target": "pin", "ttl_s": 600}));
        rig
    }

    fn raw(&self, name: &str, args: Value) -> Value {
        let req: Request = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}
        }))
        .unwrap();
        self.h.handle(req).expect("a reply").result.unwrap()
    }

    fn call(&self, name: &str, args: Value) -> Value {
        let r = self.raw(name, args);
        assert_eq!(r["isError"], false, "{name} failed: {r}");
        r["structuredContent"].clone()
    }

    fn err(&self, name: &str, args: Value) -> Value {
        let r = self.raw(name, args);
        assert_eq!(r["isError"], true, "{name} unexpectedly succeeded: {r}");
        r["structuredContent"]["error"].clone()
    }

    fn switch(&self, name: &str, value: &str) {
        std::fs::write(self.ctl.join(name), value).unwrap();
    }

    /// What ModemManager's `AT\r` probe left on an MTP: 0x0D on both buses.
    fn modem_manager_after(&self, kind: &str) {
        self.switch(&format!("late.{kind}"), "PKEY VOLUP VOLDN PSHOLD");
    }

    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(self.ctl.join("log"))
            .unwrap_or_default()
            .lines()
            .map(|l| {
                let w: Vec<&str> = l.split_whitespace().collect();
                match w.first().copied() {
                    Some("boot-overrides") => "boot-overrides".to_string(),
                    _ => w.iter().take(2).copied().collect::<Vec<_>>().join(" "),
                }
            })
            .collect()
    }
}

fn mismatched_lines(rb: &Value) -> Vec<String> {
    rb["mismatched"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["line"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_power_cycle_is_read_back_and_matches_what_the_hook_left() {
    let rig = Rig::new();
    let r = rig.call("power", json!({"device": AP, "action": "cycle"}));
    let rb = &r["pin_readback"];
    assert_eq!(rb["state"], "match", "{r}");
    assert_eq!(rb["mismatched"], json!([]), "{r}");
    assert_eq!(rb["read"]["PKEY"], 0, "{r}");
    assert!(r.get("warning").is_none(), "{r}");
    assert_eq!(rig.log(), ["power cycle", "boot-overrides"]);
}

/// Regression: the hook reported every key released and
/// the board reset every 15 s with its power key held. The readback names the
/// lines and says the board is not in the state the hook reported.
#[test]
fn a_write_after_the_hook_fails_the_action_loudly() {
    let rig = Rig::new();
    rig.modem_manager_after("power");
    let e = rig.err("power", json!({"device": AP, "action": "cycle"}));
    assert_eq!(e["code"], "PIN_READBACK_MISMATCH", "{e}");
    let rb = &e["detail"]["pin_readback"];
    assert_eq!(rb["state"], "mismatch", "{e}");
    assert_eq!(rb["commanded"]["PKEY"], 0, "{e}");
    assert_eq!(rb["read"]["PKEY"], 1, "{e}");
    assert_eq!(
        mismatched_lines(rb),
        ["VOLUP", "VOLDN", "PKEY", "PSHOLD"],
        "{e}"
    );
    let m = e["message"].as_str().unwrap_or_default();
    assert!(m.contains("PKEY") && m.contains("ModemManager"), "{e}");
    // The board WAS actuated: its epoch travels with the error.
    assert!(e["detail"]["boot_id"].is_i64(), "{e}");
    let st = rig.call("actuation_status", json!({"device": AP}));
    assert_eq!(st["last"]["pin_readback"], "mismatch", "{st}");
    // The fresh reading is the shared one: boot_overrides shows the held key
    // without another controller read.
    let o = rig.call("boot_overrides", json!({"device": AP}));
    assert_eq!(o["boot_overrides"]["state"], "latched", "{o}");
    assert_eq!(
        o["boot_overrides"]["source"], "cached_controller_read",
        "{o}"
    );
}

/// Regression: on a self-sequencing controller normal_boot said
/// "not_latching" and read nothing. With a read hook it proves the release.
#[test]
fn normal_boot_on_a_sequencing_controller_proves_the_release_by_readback() {
    let rig = Rig::new();
    let r = rig.call("normal_boot", json!({"device": AP}));
    assert_eq!(r["normal_boot"]["boot_overrides"]["state"], "clear", "{r}");
    assert_eq!(r["pin_readback"]["state"], "match", "{r}");
    assert_eq!(
        rig.log(),
        [
            "mode clear",
            "boot-overrides",
            "power cycle",
            "boot-overrides"
        ]
    );
}

#[test]
fn normal_boot_does_not_cycle_when_a_key_is_held_after_the_release() {
    let rig = Rig::new();
    rig.modem_manager_after("mode");
    let e = rig.err("normal_boot", json!({"device": AP}));
    assert_eq!(e["code"], "NORMAL_BOOT_ABORTED", "{e}");
    assert_eq!(e["detail"]["step"], "verify_overrides", "{e}");
    assert_eq!(e["detail"]["power_cycled"], false, "{e}");
    assert!(
        !rig.log().contains(&"power cycle".to_string()),
        "{:?}",
        rig.log()
    );
}

/// The 09:47Z shape: the write lands after the CYCLE, so the release verified
/// clean and the board still came up with its key held.
#[test]
fn normal_boot_fails_on_a_write_that_lands_after_the_cycle() {
    let rig = Rig::new();
    rig.modem_manager_after("power");
    let e = rig.err("normal_boot", json!({"device": AP}));
    assert_eq!(e["code"], "PIN_READBACK_MISMATCH", "{e}");
    assert_eq!(
        e["detail"]["normal_boot"]["boot_overrides"]["state"], "clear",
        "{e}"
    );
    assert!(
        mismatched_lines(&e["detail"]["pin_readback"]).contains(&"PKEY".to_string()),
        "{e}"
    );
    assert!(
        rig.log().contains(&"power cycle".to_string()),
        "{:?}",
        rig.log()
    );
}

#[test]
fn boot_mode_fails_on_a_mismatch_and_shows_what_is_held() {
    let rig = Rig::new();
    rig.modem_manager_after("mode");
    let e = rig.err("boot_mode", json!({"device": AP, "mode": "EDL"}));
    assert_eq!(e["code"], "PIN_READBACK_MISMATCH", "{e}");
    assert_eq!(e["detail"]["pin_readback"]["state"], "mismatch", "{e}");
    assert_eq!(e["detail"]["boot_overrides"]["state"], "latched", "{e}");
    // One read after the hook, shared by both answers.
    assert_eq!(rig.log(), ["mode EDL", "boot-overrides"]);
}

/// A mode that holds its line by design reads back as commanded.
#[test]
fn a_line_held_on_purpose_is_a_match() {
    let rig = Rig::new();
    let r = rig.call("boot_mode", json!({"device": AP, "mode": "EUD"}));
    assert_eq!(r["pin_readback"]["state"], "match", "{r}");
    assert_eq!(r["pin_readback"]["read"]["EUD"], 1, "{r}");
}

#[test]
fn a_line_mode_is_read_back_too() {
    let rig = Rig::new();
    rig.modem_manager_after("mode");
    let e = rig.err("boot_mode", json!({"device": AP, "mode": "USB_OFF"}));
    assert_eq!(e["code"], "PIN_READBACK_MISMATCH", "{e}");
    assert_eq!(e["detail"]["line_mode"], true, "{e}");
}

/// A hook that does not declare its levels (the Bantam) is not compared and
/// costs no extra read.
#[test]
fn a_hook_that_declares_nothing_gets_no_readback() {
    let rig = Rig::new();
    rig.switch("no_commanded", "1");
    let r = rig.call("power", json!({"device": AP, "action": "cycle"}));
    assert!(r.get("pin_readback").is_none(), "{r}");
    assert_eq!(rig.log(), ["power cycle"]);
}

#[test]
fn without_a_read_hook_the_commanded_levels_are_unverified() {
    let rig = Rig::build(false, 0);
    let r = rig.call("power", json!({"device": AP, "action": "on"}));
    assert_eq!(r["pin_readback"]["state"], "unverified", "{r}");
    assert_eq!(r["pin_readback"]["commanded"]["PKEY"], 0, "{r}");
}

/// A line the controller could not read is unknown, never a match.
#[test]
fn an_unreadable_line_is_unknown_not_a_match() {
    let rig = Rig::new();
    rig.switch("unreadable.PKEY", "");
    let r = rig.call("power", json!({"device": AP, "action": "cycle"}));
    assert_eq!(r["pin_readback"]["state"], "unknown", "{r}");
    assert_eq!(r["pin_readback"]["unread"], json!(["PKEY"]), "{r}");
}

#[test]
fn the_readback_waits_out_the_controllers_settle_time() {
    let rig = Rig::build(true, 300);
    let r = rig.call("power", json!({"device": AP, "action": "cycle"}));
    assert_eq!(r["pin_readback"]["settle_ms"], 300, "{r}");
    assert!(r["duration_ms"].as_u64().unwrap() >= 300, "{r}");
}

/// The shipped TAC profiles carry the read hook and a settle, or none of the
/// above reaches a real board.
#[test]
fn the_shipped_tac_profiles_read_their_lines_back_after_a_settle() {
    let text = include_str!("../../../../conminer.toml");
    let cfg = Config::from_toml_str(text).unwrap();
    for name in ["tac", "tac-mtp"] {
        let c = cfg.controllers.iter().find(|c| c.name == name).unwrap();
        assert_eq!(
            c.boot_overrides.as_deref(),
            Some("conminer tac-power boot-overrides --device {device}"),
            "{name}"
        );
        assert!(
            c.readback_settle_ms >= 5000,
            "{name}: {}",
            c.readback_settle_ms
        );
    }
}

/// The probe lands after the hook has exited. Only a read taken after the
/// settle time sees it, on the actions and on normal_boot's own verify step.
#[test]
fn a_write_from_after_the_hook_exits_is_caught_by_the_settled_read() {
    let rig = Rig::build(true, 1500);
    rig.switch("later.power", "PKEY");
    let e = rig.err("power", json!({"device": AP, "action": "cycle"}));
    assert_eq!(e["code"], "PIN_READBACK_MISMATCH", "{e}");

    let rig = Rig::build(true, 1500);
    rig.switch("later.mode", "PKEY");
    let e = rig.err("normal_boot", json!({"device": AP}));
    assert_eq!(e["detail"]["step"], "verify_overrides", "{e}");
    assert!(
        !rig.log().contains(&"power cycle".to_string()),
        "{:?}",
        rig.log()
    );
}
