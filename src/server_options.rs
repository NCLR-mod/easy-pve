//! Dedicated-server opt-ins. With no file (or on a read error), every flag is off.
//! The integrated world additionally follows the local player's existing settings.
//! Admins can enable individual services in config/easy_pve/server-features.txt.
use std::sync::atomic::{AtomicU32, Ordering};
use mod_api::{ConfigPath, Host, ServerHost};

pub const FLIGHT: u32 = 1;
pub const FOG: u32 = 2;
pub const MLG: u32 = 4;
pub const COORDS: u32 = 8;
pub const DROPS: u32 = 16;

static FLAGS: AtomicU32 = AtomicU32::new(0);
static TICKS: AtomicU32 = AtomicU32::new(0);

fn parse(text: &str) -> u32 {
    let mut flags = 0;
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        let flag = match key.trim() {
            "flight" => FLIGHT,
            "fog" => FOG,
            "mlg" => MLG,
            "coords" => COORDS,
            "drops" => DROPS,
            _ => 0,
        };
        if value.trim() == "true" { flags |= flag; } else { flags &= !flag; }
    }
    flags
}

pub fn enabled(flag: u32) -> bool {
    FLAGS.load(Ordering::Relaxed) & flag != 0
}

pub fn refresh(host: &dyn ServerHost) {
    // Read on the first server tick, then once per five seconds at 20 TPS.
    let n = TICKS.fetch_add(1, Ordering::Relaxed);
    if n % 100 != 0 { return; }
    let flags = ConfigPath::new("easy_pve/server-features.txt").ok()
        .and_then(|path| host.config_files().read(&path).ok())
        .and_then(|bytes| std::str::from_utf8(&bytes).ok().map(parse))
        .unwrap_or(0);
    FLAGS.store(flags, Ordering::Relaxed);
}

#[test]
fn server_options_require_explicit_true() {
    assert_eq!(parse(""), 0);
    assert_eq!(parse("flight=false\ncoords=false\nunknown=true\nfog=typo"), 0);
    assert_eq!(parse("coords = true\n drops=true"), COORDS | DROPS);
    assert_eq!(parse("coords=true\ncoords=false"), 0);
}
