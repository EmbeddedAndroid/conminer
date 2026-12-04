//! Power / EDL for a PSoC TAC ("Alpaca") board.
//!
//! The hook end of `conminer_core::psoc`. Native rather than a script for
//! the TAC's reason: the lines are levels, and the sequence and its failure
//! handling belong in one place. The PSoC is a separate CDC ACM device, so
//! the profile names it as `{controller}` and this takes it with `--port`.

use anyhow::{bail, Result};
use conminer_core::psoc::{pin_command, sequence, Psoc, PsocLink, PsocProfile, TtyLink};
use conminer_core::tac::{run_sequence, Action, Step};
use std::time::Duration;

/// Per-command deadline. The firmware answers in milliseconds; a second
/// covers a busy host without letting a dead PSoC stall the hook.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

pub fn run(action: &str, arg: &str, settle: f64, port: &str, dry_run: bool) -> Result<()> {
    if port.is_empty() {
        bail!("no PSoC port: pass --port <by-id path>. Refusing to guess which board to actuate");
    }

    // The PSoC cannot read a pin back and the board has no sense line, so
    // there is nothing to measure. Answered without opening the port, so a
    // power query never contends with an actuation.
    if action == "power-state" {
        println!("unknown (no sense line; the PSoC cannot read its pins back)");
        println!("psoc-power: power-state ok");
        return Ok(());
    }

    if action == "id" {
        let mut p = Psoc::identify(TtyLink::open(port, REPLY_TIMEOUT)?)?;
        let version = p
            .link
            .command("version")
            .map(|l| l.join(" "))
            .unwrap_or_else(|e| format!("version unreadable ({})", e.message));
        println!(
            "  PSoC board id {} ({}) on {port}: {version}",
            p.profile.board_id, p.profile.name
        );
        println!("psoc-power: id ok");
        return Ok(());
    }

    let act = match action {
        // Refused here, before the port is opened, not by `sequence` after.
        "mode" => Action::parse(arg).filter(|a| matches!(a, Action::Edl | Action::Clear)),
        "reset" => Some(Action::Cycle),
        other => {
            Action::parse(other).filter(|a| matches!(a, Action::On | Action::Off | Action::Cycle))
        }
    };
    let Some(act) = act else {
        bail!(
            "unknown PSoC {} {:?}; this controller offers on, off, cycle, reset and mode {:?} \
             (or clear)",
            if action == "mode" {
                "boot mode"
            } else {
                "action"
            },
            if action == "mode" { arg } else { action },
            conminer_core::psoc::boot_modes()
        );
    };
    let settle_ms = (settle.clamp(0.1, 60.0) * 1000.0) as u64;

    if dry_run {
        // The pin map is the board id's, which only the PSoC can say; a dry
        // run talks to nothing, so it shows the one map conminer has.
        let profile = PsocProfile::shikra();
        let steps = sequence(&profile, act, settle_ms)?;
        println!("  PSoC {} on {port} ({})", profile.name, act.as_str());
        print_steps(&profile, &steps, true);
        println!("psoc-power: dry run, nothing driven");
        return Ok(());
    }

    let mut p = Psoc::identify(TtyLink::open(port, REPLY_TIMEOUT)?)?;
    let steps = sequence(&p.profile, act, settle_ms)?;
    if let Err(e) = run_sequence(&mut p, &steps) {
        bail!(
            "{} stopped part way: {}. Lines already written stay as they are; \
             `mode clear` releases the straps",
            act.as_str(),
            e.message
        );
    }
    println!("  PSoC {} on {port} {}", p.profile.name, act.as_str());
    print_steps(&p.profile, &steps, false);
    println!("psoc-power: {} ok", act.as_str());
    Ok(())
}

fn print_steps(profile: &PsocProfile, steps: &[Step], delays: bool) {
    for step in steps {
        match step {
            Step::Set(n, v) => {
                let pin = profile.pin(n).unwrap_or_default();
                println!("    {n} = {} ({})", u8::from(*v), pin_command(pin, *v));
            }
            Step::Delay(ms) if delays => println!("    delay {ms}ms"),
            Step::Delay(_) => {}
        }
    }
}
