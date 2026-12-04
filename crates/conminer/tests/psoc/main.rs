//! Suite `psoc`: a PSoC TAC board (the Eliza EVK) driven through conminer.
//!
//! The harness is an FT4232H with four consoles and the PSoC (a Qualcomm EPM
//! device) on one hub, behind a bench hub (bound by topology) or on a root
//! port (bound by a `controller` key). Everything runs on fakes: the hook binary is
//! exercised against paths that do not exist, and the wire protocol against
//! a pty in `conminer_core::psoc`'s unit tests.

use conminer_core::config::Config;
use conminer_core::framer::ProfileSet;
use conminer_core::store::{IdentityKind, Registry};
use conminer_mcp::protocol::Request;
use conminer_mcp::{Context, Handler};
use serde_json::{json, Value};
use std::process::Command;
use std::sync::Arc;

const IF00: &str = "/dev/serial/by-id/usb-FTDI_Quad_RS232-HS-if00-port0";
const IF01: &str = "/dev/serial/by-id/usb-FTDI_Quad_RS232-HS-if01-port0";
const EPM: &str = "/dev/serial/by-id/\
    usb-QUALCOMM_Inc._Embedded_Power_Measurement__EPM__device_50000205240E1744-if01";

/// The harness hub behind a bench hub (root port 1, hub port 3): one
/// topology group, so the console binds its PSoC with no configuration.
const BENCH: [&str; 3] = [
    "pci-0000:00:14.0-usb-0:1.3.1:1.0-port0",
    "pci-0000:00:14.0-usb-0:1.3.1:1.1-port0",
    "pci-0000:00:14.0-usb-0:1.3.2:1.1",
];

struct Rig {
    dir: tempfile::TempDir,
    h: Handler,
}

impl Rig {
    fn with_config(mut cfg: Config) -> Self {
        let dir = tempfile::tempdir().unwrap();
        cfg.paths.data_dir = dir.path().to_path_buf();
        let ctx = Context::open(
            cfg,
            Arc::new(ProfileSet::builtin().unwrap()),
            Arc::new(conminer_core::clock::StepClock::default()),
        )
        .unwrap();
        Self {
            dir,
            h: Handler::new(ctx),
        }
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

    fn registry(&self) -> Registry {
        Registry::open(self.dir.path()).unwrap()
    }

    /// The EVK's harness as discovery records it, at `paths` (if00, if01,
    /// PSoC). Returns the PSoC's row id.
    fn harness(&self, paths: [&str; 3]) -> i64 {
        let mut reg = self.registry();
        for (c, p, port) in [(IF00, paths[0], 5001), (IF01, paths[1], 5002)] {
            let d = reg
                .upsert_device(c, Some(p), IdentityKind::ById, None, 1_000)
                .unwrap();
            reg.assign_port(d.id, port).unwrap();
        }
        let epm = reg
            .upsert_device(EPM, Some(paths[2]), IdentityKind::ById, None, 1_000)
            .unwrap();
        reg.set_ignored(epm.id, true).unwrap();
        epm.id
    }

    fn controls(&self, needle: &str) -> Value {
        let v = self.call("list_devices", json!({"detail": true}));
        v["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["canonical"].as_str().unwrap_or_default() == needle)
            .map(|d| d["controls"].clone())
            .unwrap_or(Value::Null)
    }
}

fn argv(v: &Value) -> Vec<String> {
    v["hook"]["command"]
        .as_array()
        .unwrap_or_else(|| panic!("no hook argv: {v}"))
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

/// `console` drives the PSoC: EDL offered, and the exact argv of power,
/// boot_mode and normal_boot.
fn assert_drives_the_psoc(rig: &Rig, console: &str) {
    let c = rig.controls(console);
    assert_eq!(c["has_power_hook"], true, "{c}");
    assert_eq!(c["boot_modes"], json!(["EDL"]), "{c}");

    let off = rig.call(
        "power",
        json!({"device": console, "action": "off", "dry_run": true}),
    );
    assert_eq!(
        argv(&off),
        [
            "conminer",
            "psoc-power",
            "off",
            "--settle",
            "1.5",
            "--port",
            EPM
        ]
    );
    let edl = rig.call(
        "boot_mode",
        json!({"device": console, "mode": "EDL", "dry_run": true}),
    );
    assert_eq!(
        argv(&edl),
        ["conminer", "psoc-power", "mode", "EDL", "--port", EPM]
    );
    let nb = rig.call("normal_boot", json!({"device": console, "dry_run": true}));
    let steps = nb["sequence"].as_array().unwrap();
    let cmd = |i: usize| steps[i]["command"].clone();
    assert_eq!(
        cmd(0),
        json!(["conminer", "psoc-power", "mode", "clear", "--port", EPM]),
        "{nb}"
    );
    assert!(cmd(1).is_null(), "nothing is held to read back: {nb}");
    assert_eq!(
        cmd(2),
        json!([
            "conminer",
            "psoc-power",
            "cycle",
            "--settle",
            "1.5",
            "--port",
            EPM
        ]),
        "{nb}"
    );
}

#[test]
fn a_psoc_on_the_consoles_hub_drives_them_with_no_config() {
    let rig = Rig::with_config(Config::default());
    rig.harness(BENCH);
    assert_drives_the_psoc(&rig, IF00);
    assert_drives_the_psoc(&rig, IF01);
}

/// The spike-001 harness: its hub sits on root port 2, so the consoles (2.1)
/// and the PSoC (2.2) land in different topology groups.
const ROOT_PORT_HUB: [&str; 3] = [
    "pci-0000:00:14.0-usb-0:2.1:1.0-port0",
    "pci-0000:00:14.0-usb-0:2.1:1.1-port0",
    "pci-0000:00:14.0-usb-0:2.2:1.1",
];

/// if00 names its PSoC, as the spike-001 site config does.
fn bound() -> Config {
    let mut c = Config::default();
    c.devices.entry(IF00.into()).or_default().controller = Some(EPM.into());
    c
}

#[test]
fn a_console_bound_to_its_psoc_drives_it_across_topology_groups() {
    let rig = Rig::with_config(bound());
    rig.harness(ROOT_PORT_HUB);
    assert_drives_the_psoc(&rig, IF00);
}

/// What the binding is for: unbound, topology refuses to bind across groups.
#[test]
fn an_unbound_sibling_console_gets_no_controller() {
    let rig = Rig::with_config(bound());
    rig.harness(ROOT_PORT_HUB);
    let c = rig.controls(IF01);
    assert_eq!(c["has_power_hook"], false, "{c}");
    let e = rig.err(
        "power",
        json!({"device": IF01, "action": "on", "dry_run": true}),
    );
    assert_eq!(e["code"], "HOOK_NOT_CONFIGURED", "{e}");
}

/// A bound controller that left the bus is not swapped for another PSoC,
/// even one that topology would bind.
#[test]
fn a_gone_bound_psoc_is_not_replaced_by_another() {
    let rig = Rig::with_config(bound());
    let epm = rig.harness(ROOT_PORT_HUB);
    {
        let mut reg = rig.registry();
        reg.set_state(epm, "gone").unwrap();
        let other = reg
            .upsert_device(
                "/dev/serial/by-id/\
                 usb-QUALCOMM_Inc._Embedded_Power_Measurement__EPM__device_FFFF0000-if01",
                Some("pci-0000:00:14.0-usb-0:2.1:1.4"),
                IdentityKind::ById,
                None,
                1_000,
            )
            .unwrap();
        reg.set_ignored(other.id, true).unwrap();
    }
    let c = rig.controls(IF00);
    assert_eq!(c["has_power_hook"], false, "{c}");
    let e = rig.err(
        "boot_mode",
        json!({"device": IF00, "mode": "EDL", "dry_run": true}),
    );
    assert_eq!(e["code"], "HOOK_NOT_CONFIGURED", "{e}");
}

/// The real hook, through the real tool: a PSoC port that is not there
/// fails the call with the hook's own reason, and the board is free after.
#[test]
fn a_failing_psoc_hook_fails_the_power_call() {
    let mut cfg = Config::default();
    let bin = env!("CARGO_BIN_EXE_conminer");
    let p = cfg
        .controllers
        .iter_mut()
        .find(|c| c.name == "tac-psoc")
        .unwrap();
    p.power = Some(format!(
        "{bin} psoc-power {{action}} --settle 0.1 --port {{controller}}"
    ));
    let rig = Rig::with_config(cfg);
    rig.harness(BENCH);
    rig.call("acquire", json!({"device": IF00, "ttl_s": 600}));

    for _ in 0..2 {
        let e = rig.err("power", json!({"device": IF00, "action": "off"}));
        assert_eq!(e["code"], "HOOK_FAILED", "{e}");
        assert!(
            e.to_string().contains("cannot open the PSoC port"),
            "the hook's reason must reach the caller: {e}"
        );
    }
}

fn hook(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_conminer"))
        .arg("psoc-power")
        .args(args)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

#[test]
fn the_hook_refuses_without_a_port() {
    let (ok, text) = hook(&["off"]);
    assert!(!ok, "{text}");
    assert!(text.contains("no PSoC port"), "{text}");
}

#[test]
fn the_hook_fails_when_the_psoc_is_missing() {
    for args in [
        &["on", "--port", "/nonexistent/psoc"][..],
        &["mode", "EDL", "--port", "/nonexistent/psoc"][..],
        &["id", "--port", "/nonexistent/psoc"][..],
    ] {
        let (ok, text) = hook(args);
        assert!(!ok, "{args:?}: {text}");
        assert!(
            text.contains("cannot open the PSoC port"),
            "{args:?}: {text}"
        );
    }
}

#[test]
fn the_hook_refuses_unknown_and_unmeasured_modes_before_opening_anything() {
    for args in [
        &["mode", "FASTBOOT", "--port", "/nonexistent/psoc"][..],
        &["mode", "UEFI", "--port", "/nonexistent/psoc"][..],
        &["bogus", "--port", "/nonexistent/psoc"][..],
        &["EDL", "--port", "/nonexistent/psoc"][..],
    ] {
        let (ok, text) = hook(args);
        assert!(!ok, "{args:?}: {text}");
        assert!(
            !text.contains("cannot open"),
            "{args:?} opened the port: {text}"
        );
    }
}

#[test]
fn power_state_is_unknown_and_touches_nothing() {
    let (ok, text) = hook(&["power-state", "--port", "/nonexistent/psoc"]);
    assert!(ok, "{text}");
    assert!(text.starts_with("unknown"), "{text}");
}

#[test]
fn a_dry_run_prints_the_pin_writes_and_drives_nothing() {
    let (ok, text) = hook(&["mode", "EDL", "--dry-run", "--port", "/nonexistent/psoc"]);
    assert!(ok, "{text}");
    for line in [
        "pedl = 1 (pin 1 54)",
        "pkey = 1 (pin 1 50)",
        "delay 1300ms",
        "pedl = 0 (pin 0 54)",
    ] {
        assert!(text.contains(line), "missing {line:?}: {text}");
    }
    assert!(text.contains("nothing driven"), "{text}");
}
