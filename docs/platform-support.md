# Platform support and speaker identity

This separates implemented code from runtime evidence. A successful build or a parser unit test is not proof that a real meeting app exposes the expected Accessibility tree. Verify the release on the intended OS, app version, browser, layout and audio hardware.

## Desktop platforms

| Platform | Implementation | Evidence / limitations |
| --- | --- | --- |
| macOS | Native desktop, audio capture, dictation, Accessibility meeting drivers | Primary tested platform. Requires appropriate microphone, system-audio and Accessibility permissions. The v0.1.2 release is a signed, notarized universal DMG (checked with `spctl` and `stapler`); behaviour on a clean install of another Mac is not independently verified. |
| Linux | PipeWire/PulseAudio capture, desktop and dictation backends | No release yet (coming soon); build from source. Not a claim of all-distro support. Compositor, global-shortcut permissions and audio routing vary. No meeting-app Accessibility speaker-name backend (`meeting_ax: None`). Test actual hardware/session before relying on it. |
| Windows | Fallback code paths | No supported system-audio meeting recording release. Do not advertise Windows support. |

## Dictation paste on Linux

Stenly sends **Ctrl+Shift+V** to recognized terminals such as Keel and **Ctrl+V** elsewhere. It looks up the focused app at paste time using Hyprland, Sway or X11 tools. Unknown apps keep the standard Ctrl+V shortcut. Stenly uses `timeout` (coreutils) to bound clipboard and focus helper calls.

On Wayland compositors with wlr data control (including Hyprland and Sway), Stenly waits for a clipboard read after sending the shortcut. If it sees none, it skips automatic Return and clipboard restoration. When you see **Copied — paste manually**, use the app's paste shortcut. A clipboard read isn't proof of insertion: a clipboard manager may read the text, or an app may reject it after reading. Other desktops use the key sender's exit status. If you always want the dictation available for manual paste, turn off **Restore clipboard** in Dictation settings.

## Speaker identity

The source of record is `crates/stenly-core/src/speakers/drivers/mod.rs`. Its historical verification means an observation from a live call, **not a new test of the current release**.

| App | Roster | Active speaker | Self | Other |
| --- | --- | --- | --- | --- |
| Teams | Historical live-tree observation | Historical live-tree observation | Not verified | Topic from window title |
| Zoom | Historical gallery observation | Label/tile implementation; unverified | Historical live-tree observation | Host tag unverified |
| Google Meet (Chrome / Arc) | **Unverified** | **Unverified** | **Unverified** | Requires consenting live-call tests in both browsers |
| Google Meet installed app (Chrome web app) | **Unverified** | **Unverified** | **Unverified** | Its window (bundle id `com.google.Chrome.app.<id>`, empty window title) is now detected and read with the same Meet driver; checked only against a synthetic page, not a live call. Attribution needs the same consenting two-person test, run in the installed app |
| Other apps | No app-specific guarantee | Generic screen-reader labels, when exposed | No guarantee | May be empty |

Remembered voiceprints and invite matching can help name a speaker, but are not a substitute for measuring attribution accuracy. User-renamed names do not prove automatic attribution. Linux has no app-specific name evidence.

## Safe Google Meet verification protocol

1. Arrange a dedicated test call with at least two consenting adults. Explain audio recording, transcription, local AX inspection and whether sanitized evidence will be retained. Use invented display names; no personal meeting titles, email addresses or unrelated tabs. Do not join a real user meeting.
2. The human creates/joins the call in Chrome, then repeats in Arc. The human handles browser login, permissions and meeting/chat clicks; the automation must not type or click into the user's apps. Use headphones; any generated speech goes only to BlackHole, never speakers.
3. Record app, browser and OS versions, date, permission state and layout. With the participants' permission, run `stenly-cli speakers dump <private-path>` and `stenly-cli speakers watch --help` to confirm current capture options before collecting time-series observations. AX dumps can contain unrelated window data: keep them private and sanitize a reviewed minimal fixture before committing it.
4. Check the roster with all participants visible and in the people panel; alternate each remote speaker and the local recorder for several non-overlapping turns. Include silence, mute/unmute, off-screen tiles, layout changes, a participant leaving/rejoining, duplicate display names and overlap. Record expected and observed values at each timestamp.
5. Verify `me` is the local participant and never a remote one. Verify live active-speaker transitions, then check the resulting transcript's attribution against the known turns. Keep the roster, active-speaker, self and final transcript outcomes separate. Repeat in Arc; a Chrome pass is not an Arc pass.
6. Only mark a capability verified with the sanitized evidence, app versions and observed limits. Wrong or missing values mean fail/partial, not pass. Leave the matrix unverified until this happens.

### Minimal extension fallback (design only)

If AX fails reproducibly, a follow-up can use a small opt-in extension restricted to `https://meet.google.com/*`. With an explicit per-call user action, read visible participant names, the self marker and speaking state. Pass only timestamped observations to a localhost/native-messaging bridge after pairing. Do not capture audio, chat contents, authentication tokens or unrelated tabs; do not post notices automatically. Version the observation schema, reject stale observations and retain manual naming when it is uncertain. Test browser permissions, reconnects, duplicate names and meeting navigation. This is a follow-up proposal, **not a shipped extension or verified solution**.
