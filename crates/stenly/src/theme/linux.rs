//! GPUI follows the settings portal, but reports Light both for an explicit
//! preference and when the portal refuses access (e.g. a newgrp launch).
use gpui::{App, AppContext, Global, Task};
use std::process::Command;

struct Fallback {
    dark: Option<bool>,
    read: Option<Task<()>>,
}
impl Global for Fallback {}

pub(super) fn fallback(cx: &App) -> Option<bool> {
    cx.try_global::<Fallback>().and_then(|state| state.dark)
}

pub(super) fn init(cx: &mut App) {
    if matches!(
        std::env::var("STENLY_APPEARANCE").as_deref(),
        Ok("light" | "dark")
    ) {
        return;
    }
    cx.set_global(Fallback {
        dark: None,
        read: None,
    });
    refresh_fallback(cx);
}

/// Probe once at startup. If the portal is unavailable, retry on activation
/// so a desktop theme change or a recovered portal doesn't require a restart.
pub(crate) fn refresh_fallback(cx: &mut App) {
    let Some(state) = cx.try_global::<Fallback>() else {
        return;
    };
    if state.read.as_ref().is_some_and(|task| !task.is_ready()) {
        return;
    }
    let task = cx.spawn(async move |cx| {
        let result = cx
            .background_spawn(async {
                let settings = ashpd::desktop::settings::Settings::new().await?;
                settings.color_scheme().await
            })
            .await;
        let dark = if result.is_err() {
            cx.background_spawn(async { gsettings_dark() }).await
        } else {
            None
        };
        cx.update(|cx| {
            if result.is_ok() {
                // GPUI already subscribes to portal changes; don't duplicate it.
                cx.remove_global::<Fallback>();
            } else {
                cx.global_mut::<Fallback>().dark = dark;
            }
            let before = super::is_dark();
            super::sync(cx);
            if before != super::is_dark() {
                cx.refresh_windows();
            }
        });
    });
    cx.global_mut::<Fallback>().read = Some(task);
}

fn gsettings_dark() -> Option<bool> {
    let output = Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    match std::str::from_utf8(&output.stdout).ok()?.trim() {
        "'prefer-dark'" => Some(true),
        "'prefer-light'" => Some(false),
        _ => None,
    }
}
