//! On wlroots and Hyprland, serve the selection ourselves so a successful
//! key stroke alone can't trigger Return or discard an unread dictation.

use anyhow::{Result, ensure};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::time::{Duration, Instant};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry::WlRegistry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop, event_created_child};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self as device, ZwlrDataControlDeviceV1 as Device},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1 as Manager,
    zwlr_data_control_offer_v1::ZwlrDataControlOfferV1 as Offer,
    zwlr_data_control_source_v1::{self as source, ZwlrDataControlSourceV1 as Source},
};

pub(super) struct Selection {
    armed: Arc<AtomicBool>,
    read: Receiver<()>,
}

impl Selection {
    /// Only preparation may fall back to a helper. Once set_selection has
    /// been sent, any failure must leave the current clipboard alone.
    pub(super) fn offer(text: &str) -> Result<Option<Self>> {
        Self::publish(Self::prepare(text))
    }

    fn publish(prepared: Result<impl FnOnce() -> Result<Self>>) -> Result<Option<Self>> {
        let publish = match prepared {
            Ok(publish) => publish,
            Err(e) => {
                tracing::debug!(error = %e, "using clipboard tool without paste confirmation");
                return Ok(None);
            }
        };
        publish().map(Some)
    }

    fn prepare(text: &str) -> Result<impl FnOnce() -> Result<Self>> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<Clipboard>(&conn)?;
        let qh = queue.handle();
        let manager: Manager = globals.bind(&qh, 1..=1, ())?;
        let seat: WlSeat = globals.bind(&qh, 1..=1, ())?;
        let device = manager.get_data_device(&seat, &qh, ());
        let source = manager.create_data_source(&qh, ());
        for mime in [
            "text/plain;charset=utf-8",
            "text/plain",
            "UTF8_STRING",
            "TEXT",
            "STRING",
        ] {
            source.offer(mime.into());
        }
        let (selection, mut state) = Self::new(text);
        Ok(move || {
            device.set_selection(Some(&source));
            queue.roundtrip(&mut state)?;
            ensure!(!state.cancelled, "Clipboard changed before paste");
            // Continue serving even on timeout or a failed key sender: the user
            // must still be able to paste manually. A new copy cancels the source.
            std::thread::Builder::new()
                .name("dictation-clipboard".into())
                .spawn(move || {
                    if let Err(e) = state.serve(&mut queue) {
                        tracing::debug!(error = %e, "clipboard dispatch stopped");
                    }
                })?;
            Ok(selection)
        })
    }

    fn new(text: &str) -> (Self, Clipboard) {
        let (tx, read) = sync_channel(1);
        let armed = Arc::new(AtomicBool::new(false));
        let state = Clipboard {
            text: text.into(),
            armed: armed.clone(),
            tx,
            transfers: Vec::new(),
            cancelled: false,
        };
        (Self { armed, read }, state)
    }

    // Called before arming or after consuming the single read receipt. When
    // another copy cancels the source the dispatch thread drops its sender.
    pub(super) fn still_owned(&self) -> bool {
        matches!(self.read.try_recv(), Err(TryRecvError::Empty))
    }

    pub(super) fn arm(&self) -> Result<()> {
        // Ignore eager clipboard managers reading the initial offer. Wayland
        // doesn't identify the reader, so later reads are still best effort.
        ensure!(self.still_owned(), "Clipboard changed before paste");
        self.armed.store(true, Ordering::Release);
        Ok(())
    }

    pub(super) fn wait_for_read(&self, timeout: Duration) -> Result<()> {
        use std::sync::mpsc::RecvTimeoutError::*;
        match self.read.recv_timeout(timeout) {
            Ok(()) => Ok(()),
            Err(Timeout) => anyhow::bail!("Copied — paste manually"),
            Err(Disconnected) => anyhow::bail!("Clipboard changed before paste"),
        }
    }
}

struct Clipboard {
    text: String,
    armed: Arc<AtomicBool>,
    tx: SyncSender<()>,
    transfers: Vec<Transfer>,
    cancelled: bool,
}

struct Transfer {
    pipe: File,
    offset: usize,
    armed: bool,
    deadline: Instant,
}

impl Clipboard {
    // A clipboard reader may never drain its pipe. Poll pending writes
    // alongside the display so cancellation and other readers still work.
    fn serve(&mut self, queue: &mut wayland_client::EventQueue<Self>) -> Result<()> {
        loop {
            queue.dispatch_pending(self)?;
            if self.cancelled {
                return Ok(());
            }
            self.flush_transfers();
            queue.flush()?;
            let Some(guard) = queue.prepare_read() else {
                continue;
            };
            let mut fds = vec![PollFd::from_borrowed_fd(
                guard.connection_fd(),
                PollFlags::IN,
            )];
            fds.extend(
                self.transfers
                    .iter()
                    .map(|t| PollFd::new(&t.pipe, PollFlags::OUT)),
            );
            let timeout = self.transfers.first().map(|t| {
                Timespec::try_from(t.deadline.saturating_duration_since(Instant::now())).unwrap()
            });
            match poll(&mut fds, timeout.as_ref()) {
                Err(rustix::io::Errno::INTR) => continue,
                result => {
                    result?;
                }
            }
            if !fds[0].revents().is_empty() {
                guard.read()?;
            }
        }
    }

    fn send(&mut self, pipe: File) {
        if self.transfers.len() >= 16
            || fcntl_getfl(&pipe)
                .and_then(|flags| fcntl_setfl(&pipe, flags | OFlags::NONBLOCK))
                .is_err()
        {
            return;
        }
        self.transfers.push(Transfer {
            pipe,
            offset: 0,
            armed: self.armed.load(Ordering::Acquire),
            deadline: Instant::now() + Duration::from_secs(2),
        });
    }

    fn flush_transfers(&mut self) {
        let bytes = self.text.as_bytes();
        self.transfers.retain_mut(|t| {
            while t.offset < bytes.len() {
                if Instant::now() >= t.deadline {
                    return false;
                }
                match t.pipe.write(&bytes[t.offset..]) {
                    Ok(0) => return false,
                    Ok(n) => t.offset += n,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => return false,
                }
            }
            if t.armed && self.armed.swap(false, Ordering::AcqRel) {
                let _ = self.tx.try_send(());
            }
            false
        });
    }
}

impl Dispatch<Source, ()> for Clipboard {
    fn event(
        state: &mut Self,
        _: &Source,
        event: source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            source::Event::Send { fd, .. } => state.send(File::from(fd)),
            source::Event::Cancelled => state.cancelled = true,
            _ => {}
        }
    }
}

impl Dispatch<Device, ()> for Clipboard {
    event_created_child!(Clipboard, Device, [device::EVT_DATA_OFFER_OPCODE => (Offer, ())]);

    fn event(
        state: &mut Self,
        _: &Device,
        event: device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let device::Event::Finished = event {
            state.cancelled = true;
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Clipboard {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Clipboard: ignore WlSeat);
delegate_noop!(Clipboard: Manager);
delegate_noop!(Clipboard: ignore Offer);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eager_reads_and_failed_transfers_do_not_confirm_paste() {
        let (selection, mut source) = Selection::new("synthetic");
        source.send(File::create("/dev/null").unwrap()); // before arming
        selection.arm().unwrap();
        source.send(File::create("/dev/full").unwrap()); // failed write
        source.flush_transfers();
        let err = selection.wait_for_read(Duration::ZERO).unwrap_err();
        assert!(err.to_string().contains("paste manually"));
        let (read, write) = std::io::pipe().unwrap();
        source.send(File::from(std::os::fd::OwnedFd::from(write)));
        source.flush_transfers();
        assert_eq!(std::io::read_to_string(read).unwrap(), "synthetic");
    }

    #[test]
    fn restore_only_while_our_source_owns_the_clipboard() {
        let (selection, mut source) = Selection::new("synthetic");
        selection.arm().unwrap();
        source.send(File::create("/dev/null").unwrap());
        source.flush_transfers();
        selection.wait_for_read(Duration::ZERO).unwrap();
        source.send(File::create("/dev/null").unwrap()); // another reader, no second receipt
        source.flush_transfers();
        assert!(selection.still_owned());
        drop(source);
        assert!(!selection.still_owned());
    }

    #[test]
    fn stalled_reader_does_not_block_another_transfer_or_ownership_loss() {
        let (_reader, writer) = rustix::pipe::pipe().unwrap();
        let capacity = rustix::pipe::fcntl_getpipe_size(&writer).unwrap();
        let (selection, mut source) = Selection::new(&"x".repeat(capacity + 1));
        selection.arm().unwrap();
        source.send(writer.into());
        source.flush_transfers();
        assert_eq!(source.transfers.len(), 1);
        assert!(selection.wait_for_read(Duration::ZERO).is_err());
        source.send(File::create("/dev/null").unwrap());
        source.flush_transfers();
        selection.wait_for_read(Duration::ZERO).unwrap();
        assert_eq!(source.transfers.len(), 1);
        drop(source);
        assert!(!selection.still_owned());
    }

    #[test]
    fn helper_is_only_allowed_before_publishing() {
        let unsupported: Result<fn() -> Result<Selection>> =
            Err(anyhow::anyhow!("no data control"));
        assert!(Selection::publish(unsupported).unwrap().is_none());
        let cancelled = Selection::publish(Ok(|| anyhow::bail!("cancelled during roundtrip")));
        assert!(
            cancelled.is_err(),
            "must not overwrite the newer copy with wl-copy"
        );
    }

    #[test]
    fn cancelled_offer_does_not_send_a_shortcut_or_claim_a_copy() {
        let (selection, source) = Selection::new("synthetic");
        drop(source);
        assert!(selection.arm().is_err());
        assert!(
            selection
                .wait_for_read(Duration::ZERO)
                .unwrap_err()
                .to_string()
                .contains("changed")
        );
    }
}
