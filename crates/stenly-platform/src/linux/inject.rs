//! Paste via the Wayland data-control protocol or desktop clipboard tools.
//! A key sender's exit status alone doesn't tell us the target pasted.

mod selection;

use anyhow::{Context, Result, bail, ensure};
use selection::Selection;
use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;
use stenly_core::platform::TextInjector;

pub(crate) fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// An executable named `cmd` is on PATH.
pub(crate) fn have(cmd: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            std::fs::metadata(dir.join(cmd))
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    })
}

/// Packages to install so [`LinuxInjector`] can paste: a clipboard tool and
/// a key sender for this session type. Empty when everything is there.
pub(crate) fn missing_tools() -> Vec<&'static str> {
    let mut out = vec![];
    if !have("timeout") {
        out.push("coreutils");
    }
    if wayland() {
        if !have("wl-copy") {
            out.push("wl-clipboard");
        }
        if !have("wtype") && !have("ydotool") {
            out.push("wtype");
        }
    } else {
        if !have("xclip") && !have("xsel") {
            out.push("xclip");
        }
        if !have("xdotool") && !have("ydotool") {
            out.push("xdotool");
        }
    }
    out
}

// Limit both the pipe transfer and helper startup. Clipboard owners fork;
// timeout exits with the parent, leaving a successful selection available.
fn clipboard_command(cmd: &str) -> Command {
    let mut command = Command::new("timeout");
    command.args(["-s", "KILL", "1", cmd]);
    command
}

fn pipe_into(cmd: &str, args: &[&str], input: &str) -> Result<()> {
    let mut c = clipboard_command(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let written = c.stdin.take().unwrap().write_all(input.as_bytes());
    // Wait for the parent, not the forked selection owner. Don't send a
    // shortcut that could paste stale text if clipboard setup failed.
    let status = c.wait()?;
    written?;
    ensure!(status.success(), "{cmd} couldn't set the clipboard");
    Ok(())
}

fn read_clipboard() -> Option<String> {
    let out = if wayland() && have("wl-paste") {
        clipboard_command("wl-paste")
            .args(["--no-newline", "--type", "text"])
            .output()
            .ok()?
    } else if have("xclip") {
        clipboard_command("xclip")
            .args(["-selection", "clipboard", "-o"])
            .output()
            .ok()?
    } else if have("xsel") {
        clipboard_command("xsel")
            .args(["--clipboard", "--output"])
            .output()
            .ok()?
    } else {
        return None;
    };
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

fn write_clipboard(text: &str) -> Result<()> {
    if wayland() && have("wl-copy") {
        return pipe_into("wl-copy", &["--type", "text/plain;charset=utf-8"], text);
    }
    if have("xclip") {
        return pipe_into("xclip", &["-selection", "clipboard"], text);
    }
    if have("xsel") {
        return pipe_into("xsel", &["--clipboard", "--input"], text);
    }
    bail!("install wl-clipboard (Wayland) or xclip (X11) so Stenly can paste")
}

fn sway_app(node: &Value) -> Option<&str> {
    if node["focused"] == true {
        return node["app_id"]
            .as_str()
            .or_else(|| node["window_properties"]["class"].as_str());
    }
    ["nodes", "floating_nodes"]
        .into_iter()
        .flat_map(|k| node[k].as_array().into_iter().flatten())
        .find_map(sway_app)
}

fn focused_app() -> Option<String> {
    let output = |cmd: &str, args: &[&str]| {
        let out = clipboard_command(cmd).args(args).output().ok()?;
        out.status.success().then_some(out.stdout)
    };
    if !wayland() {
        let class = output("xdotool", &["getactivewindow", "getwindowclassname"])?;
        return Some(String::from_utf8(class).ok()?.trim().to_owned());
    }
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        let window: Value =
            serde_json::from_slice(&output("hyprctl", &["-j", "activewindow"])?).ok()?;
        return window["class"].as_str().map(str::to_owned);
    }
    if std::env::var_os("SWAYSOCK").is_some() {
        let tree = serde_json::from_slice(&output("swaymsg", &["-r", "-t", "get_tree"])?).ok()?;
        return sway_app(&tree).map(str::to_owned);
    }
    None
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum Keys {
    Paste,
    TerminalPaste,
    Return,
}

fn paste_keys(app: &str) -> Keys {
    match app.to_ascii_lowercase().as_str() {
        "dev.keel.terminal"
        | "keel"
        | "keel-desktop"
        | "foot"
        | "alacritty"
        | "kitty"
        | "com.mitchellh.ghostty"
        | "org.wezfurlong.wezterm"
        | "org.gnome.terminal"
        | "gnome-terminal"
        | "org.kde.konsole"
        | "konsole" => Keys::TerminalPaste,
        _ => Keys::Paste,
    }
}

fn send_keys(keys: Keys) -> Result<()> {
    use Keys::*;
    let (cmd, args): (_, &[&str]) = if wayland() {
        (
            "wtype",
            match keys {
                Paste => &["-M", "ctrl", "-k", "v", "-m", "ctrl"],
                TerminalPaste => &[
                    "-M", "ctrl", "-M", "shift", "-k", "v", "-m", "shift", "-m", "ctrl",
                ],
                Return => &["-k", "Return"],
            },
        )
    } else {
        (
            "xdotool",
            &[
                "key",
                "--clearmodifiers",
                match keys {
                    Paste => "ctrl+v",
                    TerminalPaste => "ctrl+shift+v",
                    Return => "Return",
                },
            ],
        )
    };
    if have(cmd) && Command::new(cmd).args(args).status()?.success() {
        return Ok(());
    }
    if have("ydotool") {
        // 29 = KEY_LEFTCTRL, 42 = KEY_LEFTSHIFT, 47 = KEY_V, 28 = KEY_ENTER
        let args: &[&str] = match keys {
            Paste => &["key", "29:1", "47:1", "47:0", "29:0"],
            TerminalPaste => &["key", "29:1", "42:1", "47:1", "47:0", "42:0", "29:0"],
            Return => &["key", "28:1", "28:0"],
        };
        if Command::new("ydotool").args(args).status()?.success() {
            return Ok(());
        }
    }
    bail!("install wtype (Wayland), xdotool (X11) or ydotool so Stenly can paste")
}

fn check_test_focus(app: &str) -> Result<()> {
    if let Ok(only) = std::env::var("STENLY_PASTE_ONLY_INTO") {
        ensure!(
            !only.is_empty() && app == only,
            "Test paste skipped: focus changed"
        );
    }
    Ok(())
}

// A concurrent wl-paste snapshot could acknowledge our own pending paste.
// Reject overlapping pastes, but wait out an already-running restore instead
// of losing a new dictation. Restores never queue behind a live paste.
#[derive(Default)]
struct PasteGate {
    active: std::sync::Mutex<()>,
    clipboard: std::sync::Mutex<()>,
}

impl PasteGate {
    fn paste(&self, run: impl FnOnce() -> Result<()>) -> Result<()> {
        let _active = self
            .active
            .try_lock()
            .map_err(|_| anyhow::anyhow!("Paste already in progress"))?;
        let _clipboard = self.clipboard.lock().unwrap_or_else(|e| e.into_inner());
        run()
    }

    fn restore(&self, run: impl FnOnce()) {
        if let Ok(_guard) = self.clipboard.try_lock() {
            run();
        }
    }
}

static GATE: std::sync::LazyLock<PasteGate> = std::sync::LazyLock::new(PasteGate::default);

pub struct LinuxInjector;

impl TextInjector for LinuxInjector {
    fn paste(&self, text: &str, restore_after: Option<Duration>) -> Result<()> {
        GATE.paste(|| paste_at_cursor(text, restore_after))
    }

    fn press_return(&self) -> Result<()> {
        if std::env::var_os("STENLY_PASTE_ONLY_INTO").is_some() {
            check_test_focus(&focused_app().unwrap_or_default())?;
        }
        send_keys(Keys::Return).context("Couldn't send Return")
    }

    fn frontmost_app(&self) -> Option<String> {
        focused_app()
    }

    fn copy(&self, text: &str) -> Result<()> {
        write_clipboard(text)
    }
}

fn paste_at_cursor(text: &str, restore_after: Option<Duration>) -> Result<()> {
    let previous = restore_after.and_then(|_| read_clipboard());
    let selection = if wayland() {
        Selection::offer(text)?
    } else {
        None
    };
    if selection.is_none() {
        write_clipboard(text).context("Couldn't copy dictation")?;
    }
    std::thread::sleep(Duration::from_millis(60));
    let app = focused_app().unwrap_or_default();
    check_test_focus(&app)?;
    if let Some(selection) = &selection {
        selection.arm()?;
    }
    send_keys(paste_keys(&app)).context("Copied — paste manually")?;
    if let Some(selection) = &selection {
        selection.wait_for_read(Duration::from_millis(700))?;
    }
    if let (Some(d), Some(prev)) = (restore_after, previous) {
        let pasted = text.to_owned();
        std::thread::spawn(move || {
            std::thread::sleep(d);
            GATE.restore(|| {
                // Prefer ownership over text equality: even copying the same
                // words again should cancel a pending restore.
                let unchanged = match selection {
                    Some(owner) => owner.still_owned(),
                    None => read_clipboard().as_deref() == Some(&pasted),
                };
                if unchanged {
                    let _ = write_clipboard(&prev);
                }
            });
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_shortcut_uses_app_identity_not_window_title() {
        assert_eq!(paste_keys("dev.keel.Terminal"), Keys::TerminalPaste);
        assert_eq!(paste_keys("com.mitchellh.ghostty"), Keys::TerminalPaste);
        assert_eq!(paste_keys("T3 Code"), Keys::Paste);
        assert_eq!(paste_keys("Keel docs — Chromium"), Keys::Paste);
        assert_eq!(paste_keys(""), Keys::Paste);
    }

    #[test]
    fn finds_focused_floating_window_on_sway() {
        let tree = serde_json::json!({"nodes": [{
            "nodes": [{"focused": false, "app_id": "foot"}],
            "floating_nodes": [{"focused": true, "app_id": "dev.keel.Terminal"}]
        }]});
        assert_eq!(sway_app(&tree), Some("dev.keel.Terminal"));
        assert_eq!(sway_app(&Value::Null), None);
    }

    #[test]
    fn retry_is_rejected_before_it_can_read_the_pending_selection() {
        let gate = PasteGate::default();
        gate.paste(|| {
            let error = gate
                .paste(|| panic!("retry took a clipboard snapshot"))
                .unwrap_err();
            assert_eq!(error.to_string(), "Paste already in progress");
            gate.restore(|| panic!("restore overtook a live paste"));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn new_dictation_waits_for_started_restore() {
        let gate = PasteGate::default();
        std::thread::scope(|scope| {
            let (ready, started) = std::sync::mpsc::channel();
            let (finish, paused) = std::sync::mpsc::channel();
            let gate = &gate;
            scope.spawn(move || {
                gate.restore(|| {
                    ready.send(()).unwrap();
                    paused.recv_timeout(Duration::from_secs(2)).unwrap();
                })
            });
            started.recv().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            let paste = scope.spawn(move || {
                gate.paste(|| {
                    tx.send(()).unwrap();
                    Ok(())
                })
            });
            assert!(matches!(
                rx.recv_timeout(Duration::from_millis(30)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            finish.send(()).unwrap();
            paste.join().unwrap().unwrap();
            rx.recv().unwrap();
        });
    }

    #[test]
    fn clipboard_helper_nonzero_exit_is_a_failure() {
        assert!(pipe_into("sh", &["-c", "read -r line; exit 1"], "synthetic\n").is_err());
    }
}
