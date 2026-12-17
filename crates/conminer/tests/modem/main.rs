//! Suite `modem`: conminer keeps ModemManager off the TAC FTDIs it drives as
//! GPIO, and `diagnose` says when it has not.
//!
//! The bus (`CONMINER_USB_FIXTURE`) and the host's `/sys` and `/run/udev`
//! (`CONMINER_SYS_ROOT`, `CONMINER_UDEV_ROOT`) are fixtures: these tests never
//! read the host they run on. The variables are process-wide, so this is one
//! sequential test.

use conminer_core::config::Config;
use conminer_core::framer::ProfileSet;
use conminer_core::store::{IdentityKind, Registry};
use conminer_mcp::protocol::Request;
use conminer_mcp::{Context, Handler};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

const MTP: &str = "/dev/serial/by-id/usb-FTDI_ALPACA-LITE_MTP_DEBUG_BOARD_FTTEST01-if00-port0";
const OTHER: &str = "/dev/serial/by-id/usb-FTDI_Quad_RS232-HS_FTQUAD01-if00-port0";

fn bus(dir: &Path) {
    let rows = json!([
        {"vendor_id": 0x0403, "product_id": 0x6011, "port_path": "1-1.4",
         "serial": "FTTEST01", "product": "ALPACA-LITE MTP DEBUG BOARD", "live": true},
        {"vendor_id": 0x0403, "product_id": 0x6011, "port_path": "1-1.5",
         "serial": "FTQUAD01", "product": "Quad RS232-HS", "live": true},
    ]);
    let path = dir.join("usb.json");
    std::fs::write(&path, rows.to_string()).unwrap();
    std::env::set_var("CONMINER_USB_FIXTURE", &path);
}

/// The MTP's two GPIO interfaces (if02, if03) bound to ttyUSB8/9, each with
/// the given udev record.
fn host(root: &Path, record: &str) {
    for (i, tty, minor) in [(2, "ttyUSB8", 8), (3, "ttyUSB9", 9)] {
        std::fs::create_dir_all(root.join(format!("sys/bus/usb/devices/1-1.4:1.{i}/{tty}")))
            .unwrap();
        let class = root.join(format!("sys/class/tty/{tty}"));
        std::fs::create_dir_all(&class).unwrap();
        std::fs::write(class.join("dev"), format!("188:{minor}\n")).unwrap();
        std::fs::create_dir_all(root.join("udev/data")).unwrap();
        std::fs::write(root.join(format!("udev/data/c188:{minor}")), record).unwrap();
    }
    std::env::set_var("CONMINER_SYS_ROOT", root.join("sys"));
    std::env::set_var("CONMINER_UDEV_ROOT", root.join("udev"));
}

fn handler(dir: &Path) -> Handler {
    let mut cfg = Config::default();
    cfg.paths.data_dir = dir.to_path_buf();
    let mut reg = Registry::open(dir).unwrap();
    for path in [MTP, OTHER] {
        let d = reg
            .upsert_device(path, None, IdentityKind::ById, None, 0)
            .unwrap();
        reg.set_state(d.id, "listening").unwrap();
    }
    let clock = Arc::new(conminer_core::clock::StepClock::default());
    Handler::new(Context::open(cfg, Arc::new(ProfileSet::builtin().unwrap()), clock).unwrap())
}

fn diagnose(h: &Handler, device: &str) -> Value {
    let req: Request = serde_json::from_value(json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "diagnose", "arguments": {"device": device, "wait_ms": 100}}
    }))
    .unwrap();
    let r = h.handle(req).expect("a reply").result.unwrap();
    assert_eq!(r["isError"], false, "{r}");
    r["structuredContent"].clone()
}

fn cli(args: &[&str]) -> String {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_conminer"))
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn modem_manager_is_kept_off_tac_gpio_and_diagnose_says_when_it_is_not() {
    let dir = tempfile::tempdir().unwrap();
    bus(dir.path());

    // ---- one rule per TAC type, whatever is on the bus ---------------------
    let rules = cli(&["modem-rules"]);
    assert!(
        rules.contains(
            "ATTRS{idVendor}==\"0403\", ATTRS{idProduct}==\"6011\", \
             ATTRS{product}==\"ALPACA-LITE MTP DEBUG BOARD\", ENV{ID_MM_DEVICE_IGNORE}=\"1\""
        ),
        "{rules}"
    );
    assert!(!rules.contains("FTTEST01"), "never per serial: {rules}");
    assert!(
        !rules.contains("Quad RS232-HS"),
        "a plain UART adapter is not ours to hide: {rules}"
    );

    let rules_dir = dir.path().join("rules.d");
    std::fs::create_dir_all(&rules_dir).unwrap();
    let d = rules_dir.to_str().unwrap();
    assert!(cli(&["modem-rules", "--write", d]).starts_with("wrote "));
    assert!(cli(&["modem-rules", "--write", d]).starts_with("unchanged "));
    assert_eq!(
        std::fs::read_to_string(rules_dir.join(conminer_core::modem::RULES_FILE)).unwrap(),
        rules
    );

    // ---- diagnose reads the live udev records -------------------------------
    let h = handler(dir.path());
    let fake = dir.path().join("host");
    // The reported shape: candidates, no ignore flag.
    host(&fake, "E:ID_MM_CANDIDATE=1\nE:ID_SERIAL_SHORT=FTTEST01\n");
    let r = diagnose(&h, MTP);
    let mm = &r["modem_manager"];
    assert_eq!(mm["state"], "exposed", "{r}");
    assert_eq!(mm["controller"]["serial"], "FTTEST01", "{r}");
    assert_eq!(
        mm["interfaces"],
        json!([
            {"interface": 2, "tty": "ttyUSB8", "state": "exposed"},
            {"interface": 3, "tty": "ttyUSB9", "state": "exposed"},
        ]),
        "{r}"
    );
    assert!(
        r["verdict"].as_str().unwrap().contains("ModemManager"),
        "the verdict must say it: {r}"
    );

    // With the rule in effect.
    host(&fake, "E:ID_MM_CANDIDATE=1\nE:ID_MM_DEVICE_IGNORE=1\n");
    let r = diagnose(&h, MTP);
    assert_eq!(r["modem_manager"]["state"], "guarded", "{r}");
    assert!(
        !r["verdict"].as_str().unwrap().contains("ModemManager"),
        "{r}"
    );

    // Records that cannot be read are unknown, never guarded.
    std::fs::remove_dir_all(fake.join("udev")).unwrap();
    assert_eq!(diagnose(&h, MTP)["modem_manager"]["state"], "unknown");

    // A board on a plain UART adapter has nothing to guard.
    assert_eq!(
        diagnose(&h, OTHER)["modem_manager"]["state"],
        "not_applicable"
    );

    for v in [
        "CONMINER_USB_FIXTURE",
        "CONMINER_SYS_ROOT",
        "CONMINER_UDEV_ROOT",
    ] {
        std::env::remove_var(v);
    }
}
