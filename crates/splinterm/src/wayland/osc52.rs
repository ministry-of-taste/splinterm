//! The Window side of OSC 52 (Plan 0074 M2, amended for mixed local+remote tabs).
//!
//! The panes this Window controls hand it their programs' clipboard sets
//! and queries through its [`crate::osc52::Osc52Hub`]. Once per event-loop
//! turn the Window publishes each allowed set as its own selection, with
//! its newest input serial, and answers each query from its clipboard or
//! primary selection: text only, read off the event loop within a bound.
//! A selection this Window owns is answered from its own copy, with no
//! read at all.
//!
//! In a mixed local+remote Window, OSC 52 is strictly gated per endpoint via
//! [`crate::osc52::EndpointOsc52Policies`]: local tabs use `[clipboard] osc52`,
//! while remote tabs use `[remote] osc52` (default `copy`, preventing remote
//! programs from silently reading local clipboard secrets).

use std::{
    os::fd::OwnedFd,
    sync::{Arc, Weak},
};

use splinterm_protocol::ClipboardSelection;
use tokio::sync::oneshot;
use wayland_client::QueueHandle;

use crate::osc52::{
    Osc52Hub, Osc52Policy, Osc52Request, Osc52Source, QUERY_READ_TIMEOUT, query_answer,
};

use super::{
    App,
    clipboard::{
        ACTIVE_CLIPBOARD_WORKERS, MAX_CLIPBOARD_BYTES, accepted_text_mime,
        read_clipboard_with_deadline, try_clipboard_worker,
    },
};

impl App {
    fn source_policy(&self, source: &Weak<Osc52Source>) -> Osc52Policy {
        let pane = &self.panes.pane;
        let controlled = pane
            .snapshot
            .as_ref()
            .filter(|_| {
                pane.controller_active
                    && !self.pty_input_blocked()
                    && pane
                        .commands
                        .as_ref()
                        .is_some_and(|commands| !commands.is_closed())
            })
            .map(|snapshot| (snapshot.splint_id, snapshot.incarnation));
        Osc52Source::policy(
            source,
            self.clipboard.osc52_policies,
            &self.tab_state.active_endpoint,
            controlled,
        )
    }

    pub(super) fn apply_osc52_requests(&mut self, queue_handle: &QueueHandle<Self>) {
        let Some(hub) = self.clipboard.osc52.clone() else {
            return;
        };
        for request in hub.drain() {
            let policy = self.source_policy(request.source());
            match request {
                Osc52Request::Set {
                    selection, text, ..
                } => {
                    let Some(serial) = self.input.last_input_serial.filter(|_| policy.allows_set())
                    else {
                        continue;
                    };
                    let primary = matches!(selection, ClipboardSelection::Primary);
                    self.publish_clipboard_payload(queue_handle, serial, primary, text.as_bytes());
                }
                Osc52Request::Query {
                    source,
                    selection,
                    answer,
                } => {
                    // Never request data from the compositor on a denied query.
                    if answer.is_closed() || !policy.allows_read() {
                        let _ = answer.send(Vec::new());
                    } else if let Some(text) = self.own_selection_answer(selection, policy) {
                        let _ = answer.send(text);
                    } else if let Some(pipe) = self.osc52_read_pipe(selection) {
                        spawn_osc52_read(
                            pipe,
                            hub.clone(),
                            source,
                            self.input.input_generation,
                            answer,
                        );
                    } else {
                        let _ = answer.send(Vec::new());
                    }
                }
                Osc52Request::ReadCompleted {
                    generation,
                    answer,
                    read,
                    ..
                } => {
                    let _ = answer.send(completed_answer(
                        policy,
                        self.input.input_generation,
                        generation,
                        read,
                    ));
                }
            }
        }
    }

    /// The answer from the selection's text when this Window owns it, so a
    /// read needs no Wayland round trip and no clipboard worker.
    fn own_selection_answer(
        &self,
        selection: ClipboardSelection,
        policy: Osc52Policy,
    ) -> Option<Vec<u8>> {
        match selection {
            ClipboardSelection::Clipboard => own_answer(policy, &self.clipboard.clipboard_sources),
            ClipboardSelection::Primary => own_answer(policy, &self.clipboard.primary_sources),
        }
    }

    /// A pipe that receives the selection's text, if it offers text.
    fn osc52_read_pipe(&self, selection: ClipboardSelection) -> Option<OwnedFd> {
        match selection {
            ClipboardSelection::Clipboard => {
                let offer = self.clipboard.clipboard_offer.as_ref()?;
                let mime = offer.with_mime_types(accepted_text_mime)?;
                offer.receive(mime).ok().map(OwnedFd::from)
            }
            ClipboardSelection::Primary => {
                let offer = self.clipboard.primary_offer.as_ref()?;
                let mime = offer.with_mime_types(accepted_text_mime)?;
                offer.receive(mime).ok().map(OwnedFd::from)
            }
        }
    }
}

/// Reads a query's answer on a clipboard worker thread, within
/// [`QUERY_READ_TIMEOUT`] and [`MAX_CLIPBOARD_BYTES`]; anything else, or no
/// free worker, answers empty.
fn spawn_osc52_read(
    pipe: OwnedFd,
    hub: Osc52Hub,
    source: Weak<Osc52Source>,
    generation: u64,
    answer: oneshot::Sender<Vec<u8>>,
) {
    let Some(permit) = try_clipboard_worker(&ACTIVE_CLIPBOARD_WORKERS) else {
        let _ = answer.send(Vec::new());
        return;
    };
    std::thread::spawn(move || {
        let _permit = permit;
        let read = read_clipboard_with_deadline(&pipe, QUERY_READ_TIMEOUT, MAX_CLIPBOARD_BYTES);
        hub.push(Osc52Request::ReadCompleted {
            source,
            generation,
            answer,
            read: read.ok(),
        });
    });
}

fn completed_answer(
    policy: Osc52Policy,
    current: u64,
    started: u64,
    read: Option<Vec<u8>>,
) -> Vec<u8> {
    if current != started {
        return Vec::new();
    }
    query_answer(policy, read)
}

/// The answer from a selection this Window owns, under `policy`: its newest
/// source's text, as a Wayland read of it would give. `None` when the Window
/// owns no source for it.
fn own_answer<S>(policy: Osc52Policy, sources: &[(S, Arc<[u8]>)]) -> Option<Vec<u8>> {
    let (_, payload) = sources.last()?;
    Some(query_answer(policy, Some(payload.to_vec())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{endpoint::EndpointId, osc52::EndpointOsc52Policies};

    #[test]
    fn async_read_rechecks_the_focus_generation_and_policy() {
        let secret = || Some(b"first".to_vec());
        assert_eq!(
            completed_answer(Osc52Policy::CopyPaste, 3, 3, secret()),
            b"first"
        );
        assert!(completed_answer(Osc52Policy::CopyPaste, 5, 3, secret()).is_empty());
        assert!(completed_answer(Osc52Policy::Copy, 3, 3, secret()).is_empty());
        assert!(completed_answer(Osc52Policy::Off, 3, 3, secret()).is_empty());
    }

    #[test]
    fn a_selection_this_window_owns_is_answered_from_its_own_copy() {
        let own = [((), Arc::<[u8]>::from(&b"hi"[..]))];
        assert_eq!(
            own_answer(Osc52Policy::CopyPaste, &own),
            Some(b"hi".to_vec())
        );
        // The policy still applies.
        assert_eq!(own_answer(Osc52Policy::Copy, &own), Some(Vec::new()));
        assert_eq!(own_answer(Osc52Policy::Off, &own), Some(Vec::new()));
        // Text only, within the read bound.
        let binary = [((), Arc::<[u8]>::from(&[0xff, 0xfe][..]))];
        assert_eq!(
            own_answer(Osc52Policy::CopyPaste, &binary),
            Some(Vec::new())
        );
        let large = vec![b'x'; MAX_CLIPBOARD_BYTES + 1];
        let large = [((), Arc::<[u8]>::from(large))];
        assert_eq!(own_answer(Osc52Policy::CopyPaste, &large), Some(Vec::new()));
        // Owning nothing, the Window reads the compositor's selection.
        assert_eq!(own_answer::<()>(Osc52Policy::CopyPaste, &[]), None);
    }

    #[test]
    fn mixed_tab_osc52_policy_isolates_remote_reads_from_local_clipboard() {
        let policies = EndpointOsc52Policies::default();
        let local = EndpointId::Local;
        let remote = EndpointId::remote("wintermute").unwrap();
        let own_secret = [((), Arc::<[u8]>::from(&b"local-secret"[..]))];

        let local_policy = policies.policy_for(&local);
        let remote_policy = policies.policy_for(&remote);
        assert_eq!(local_policy, Osc52Policy::CopyPaste);
        assert_eq!(remote_policy, Osc52Policy::Copy);

        assert!(local_policy.allows_set() && local_policy.allows_read());
        assert!(remote_policy.allows_set() && !remote_policy.allows_read());
        assert_eq!(
            own_answer(local_policy, &own_secret),
            Some(b"local-secret".to_vec())
        );
        assert_eq!(
            own_answer(remote_policy, &own_secret),
            Some(Vec::new()),
            "remote tab must never read local clipboard secrets by default"
        );
    }
}
