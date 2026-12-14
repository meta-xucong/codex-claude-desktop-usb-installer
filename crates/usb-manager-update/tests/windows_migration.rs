//! Exercise disk migration in an ordinary Windows test process. The actual
//! launcher is a GUI program with a requireAdministrator manifest.
#![cfg(windows)]
#![allow(dead_code, unexpected_cfgs)]
fn show_error(reason: &str) {
    panic!("unexpected interactive prompt: {reason}");
}
#[path = "../../../tools/codex-usb-launcher/src/update.rs"]
mod update;
