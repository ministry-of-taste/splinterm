//! OSC 52 clipboard requests a Window's panes hand its frontend (Plan 0074
//! M2).
//!
//! A program in a pane sets or reads the clipboard with OSC 52. The daemon
//! sends each request only to the Window that controls the pane, on that
//! pane's control subscription. The pane's controller hands it to the
//! Window's [`Osc52Hub`]; the frontend publishes a set as its own clipboard
//! selection and answers a query with its clipboard text, as
//! `clipboard.osc52` allows.
//!
//! A query's answer always comes back: the text, or nothing when the
//! configuration refuses, the clipboard holds no text, or the read takes too
//! long. The program then gets the empty reply.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError, Weak},
    task::Waker,
    time::Duration,
};

use splinterm_core::SplintId;
use splinterm_protocol::ClipboardSelection;
use tokio::sync::oneshot;

use crate::endpoint::EndpointId;

/// How long a pane waits for its Window's answer before answering empty.
/// Shorter than the daemon's own wait, so the program hears the answer.
pub const QUERY_ANSWER_TIMEOUT: Duration = Duration::from_millis(1_500);

/// How long the frontend reads its clipboard for one query.
pub const QUERY_READ_TIMEOUT: Duration = Duration::from_millis(1_200);

/// Requests the hub holds for the frontend. Sets are coalesced per
/// selection; past this, the oldest request is dropped, and a dropped
/// query is answered empty.
const MAX_QUEUED_REQUESTS: usize = 8;

/// What programs in a Window's panes may do with its clipboard through
/// OSC 52: `clipboard.osc52`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Osc52Policy {
    /// Programs may set and read the clipboard.
    #[default]
    CopyPaste,
    /// Programs may set the clipboard; a read gets nothing.
    Copy,
    /// Programs may do neither; a read gets nothing.
    Off,
}

impl Osc52Policy {
    /// Parses a `clipboard.osc52` value.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "copy-paste" => Some(Self::CopyPaste),
            "copy" => Some(Self::Copy),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// Whether a program may set the clipboard.
    #[must_use]
    pub const fn allows_set(self) -> bool {
        matches!(self, Self::CopyPaste | Self::Copy)
    }

    /// Whether a program may read the clipboard.
    #[must_use]
    pub const fn allows_read(self) -> bool {
        matches!(self, Self::CopyPaste)
    }
}

/// A live controller on one particular endpoint and process. The controller
/// holds the only strong reference. Queued requests cannot extend its lease.
#[derive(Debug)]
pub struct Osc52Source {
    endpoint: EndpointId,
    splint_id: SplintId,
    incarnation: u64,
}

impl Osc52Source {
    #[must_use]
    pub(crate) fn policy(
        source: &Weak<Self>,
        policies: EndpointOsc52Policies,
        active: &EndpointId,
        controlled_pane: Option<(SplintId, u64)>,
    ) -> Osc52Policy {
        let Some(source) = source.upgrade() else {
            return Osc52Policy::Off;
        };
        if &source.endpoint != active
            || controlled_pane != Some((source.splint_id, source.incarnation))
        {
            return Osc52Policy::Off;
        }
        policies.policy_for(&source.endpoint)
    }
}

/// One program request for the frontend.
#[derive(Debug)]
pub enum Osc52Request {
    /// Publish `text` as `selection`.
    Set {
        source: Weak<Osc52Source>,
        selection: ClipboardSelection,
        text: String,
    },
    /// Answer with `selection`'s text through `answer`; dropping it answers
    /// empty.
    Query {
        source: Weak<Osc52Source>,
        selection: ClipboardSelection,
        answer: oneshot::Sender<Vec<u8>>,
    },
    /// A worker finished reading a selection. Only the frontend may release
    /// the result, after checking the origin, current policy and focus again.
    ReadCompleted {
        source: Weak<Osc52Source>,
        generation: u64,
        answer: oneshot::Sender<Vec<u8>>,
        read: Option<Vec<u8>>,
    },
}

impl Osc52Request {
    pub(crate) fn source(&self) -> &Weak<Osc52Source> {
        match self {
            Self::Set { source, .. }
            | Self::Query { source, .. }
            | Self::ReadCompleted { source, .. } => source,
        }
    }
}

#[derive(Debug, Default)]
struct HubInner {
    queue: Mutex<VecDeque<Osc52Request>>,
    waker: Mutex<Option<Waker>>,
}

/// One Window's OSC 52 requests, shared by its panes' controllers and its
/// frontend. Clones share the same queue. Until a frontend installs its
/// waker, as for a client without a Window, requests are dropped at once:
/// sets are lost and queries answered empty.
#[derive(Clone, Debug, Default)]
pub struct Osc52Hub {
    inner: Arc<HubInner>,
    endpoint: EndpointId,
    source: Option<Arc<Osc52Source>>,
}

impl Osc52Hub {
    /// Route a different endpoint to this Window's same queue and waker.
    #[must_use]
    pub(crate) fn for_endpoint(&self, endpoint: EndpointId) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            endpoint,
            source: None,
        }
    }

    /// Mint an origin for the lifetime of one controller subscription.
    #[must_use]
    pub fn for_pane(&self, splint_id: SplintId, incarnation: u64) -> Self {
        let source = Arc::new(Osc52Source {
            endpoint: self.endpoint.clone(),
            splint_id,
            incarnation,
        });
        Self {
            source: Some(source),
            ..self.clone()
        }
    }

    fn origin(&self) -> Weak<Osc52Source> {
        self.source.as_ref().map_or_else(Weak::new, Arc::downgrade)
    }

    /// Wakes the frontend's event loop whenever a request arrives.
    pub fn set_waker(&self, waker: Waker) {
        *self
            .inner
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(waker);
    }

    /// Hands a set from the daemon to the frontend. `data` is base64 text;
    /// anything else is dropped.
    pub fn set(&self, selection: ClipboardSelection, data: &str) {
        let Some(text) = splinterm_protocol::decode_clipboard_data(data)
            .ok()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .filter(|text| !text.is_empty())
        else {
            return;
        };
        self.push(Osc52Request::Set {
            source: self.origin(),
            selection,
            text,
        });
    }

    /// Hands a query to the frontend; the receiver yields its answer, or an
    /// error when the frontend dropped it, which means empty.
    #[must_use]
    pub fn query(&self, selection: ClipboardSelection) -> oneshot::Receiver<Vec<u8>> {
        let (answer, receiver) = oneshot::channel();
        self.push(Osc52Request::Query {
            source: self.origin(),
            selection,
            answer,
        });
        receiver
    }

    /// Takes every waiting request, oldest first.
    #[must_use]
    pub fn drain(&self) -> Vec<Osc52Request> {
        self.queue().drain(..).collect()
    }

    pub(crate) fn push(&self, request: Osc52Request) {
        let waker = self
            .inner
            .waker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(waker) = waker else {
            return;
        };
        {
            let mut queue = self.queue();
            if let Osc52Request::Set {
                source, selection, ..
            } = &request
            {
                queue.retain(|queued| {
                    !matches!(queued, Osc52Request::Set { source: other, selection: set, .. }
                    if set == selection && Weak::ptr_eq(source, other))
                });
            }
            if queue.len() >= MAX_QUEUED_REQUESTS {
                queue.pop_front();
            }
            queue.push_back(request);
        }
        waker.wake();
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, VecDeque<Osc52Request>> {
        self.inner
            .queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Per-endpoint OSC 52 policies: local panes follow `[clipboard] osc52`
/// (default `copy-paste`), while remote panes follow `[remote] osc52`
/// (default `copy`, preventing remote programs from silently reading local
/// clipboard secrets).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EndpointOsc52Policies {
    pub local: Osc52Policy,
    pub remote: Osc52Policy,
}

impl Default for EndpointOsc52Policies {
    fn default() -> Self {
        Self {
            local: Osc52Policy::CopyPaste,
            remote: Osc52Policy::Copy,
        }
    }
}

impl EndpointOsc52Policies {
    /// Returns the effective [`Osc52Policy`] for `endpoint`.
    #[must_use]
    pub const fn policy_for(self, endpoint: &EndpointId) -> Osc52Policy {
        policy_for_endpoint(endpoint, self.local, self.remote)
    }

    /// Whether programs on `endpoint` may set the local clipboard via OSC 52.
    #[must_use]
    pub const fn allows_set(self, endpoint: &EndpointId) -> bool {
        self.policy_for(endpoint).allows_set()
    }

    /// Whether programs on `endpoint` may read the local clipboard via OSC 52.
    #[must_use]
    pub const fn allows_read(self, endpoint: &EndpointId) -> bool {
        self.policy_for(endpoint).allows_read()
    }

    /// Answers an OSC 52 query originating from `endpoint`.
    #[must_use]
    pub fn query_answer(self, endpoint: &EndpointId, read: Option<Vec<u8>>) -> Vec<u8> {
        query_answer(self.policy_for(endpoint), read)
    }
}

/// Resolves the effective OSC 52 policy for `endpoint`.
#[must_use]
pub const fn policy_for_endpoint(
    endpoint: &EndpointId,
    local: Osc52Policy,
    remote: Osc52Policy,
) -> Osc52Policy {
    match endpoint {
        EndpointId::Local => local,
        EndpointId::Remote(_) => remote,
    }
}

/// The text a query answers with under `policy`: the clipboard's text, or
/// nothing when the policy refuses or the clipboard read gave no UTF-8 text.
#[must_use]
pub fn query_answer(policy: Osc52Policy, read: Option<Vec<u8>>) -> Vec<u8> {
    if !policy.allows_read() {
        return Vec::new();
    }
    read.filter(|bytes| {
        bytes.len() <= splinterm_protocol::MAX_CLIPBOARD_BYTES && std::str::from_utf8(bytes).is_ok()
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::task::Wake;

    use super::*;

    struct Count(Mutex<usize>);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            *self.0.lock().unwrap() += 1;
        }
    }

    fn hub() -> (Osc52Hub, Arc<Count>) {
        let hub = Osc52Hub::default();
        let count = Arc::new(Count(Mutex::new(0)));
        hub.set_waker(Waker::from(Arc::clone(&count)));
        (hub, count)
    }

    #[test]
    fn policies_parse_and_gate_sets_and_reads() {
        assert_eq!(Osc52Policy::default(), Osc52Policy::CopyPaste);
        assert_eq!(
            Osc52Policy::parse("copy-paste"),
            Some(Osc52Policy::CopyPaste)
        );
        assert_eq!(Osc52Policy::parse("copy"), Some(Osc52Policy::Copy));
        assert_eq!(Osc52Policy::parse("off"), Some(Osc52Policy::Off));
        assert_eq!(Osc52Policy::parse("yes"), None);
        assert_eq!(Osc52Policy::parse("Copy"), None);
        assert!(Osc52Policy::CopyPaste.allows_set() && Osc52Policy::CopyPaste.allows_read());
        assert!(Osc52Policy::Copy.allows_set() && !Osc52Policy::Copy.allows_read());
        assert!(!Osc52Policy::Off.allows_set() && !Osc52Policy::Off.allows_read());
    }

    #[test]
    fn a_query_is_answered_only_with_text_the_policy_allows() {
        let text = Some(b"hi".to_vec());
        assert_eq!(query_answer(Osc52Policy::CopyPaste, text.clone()), b"hi");
        assert!(query_answer(Osc52Policy::Copy, text.clone()).is_empty());
        assert!(query_answer(Osc52Policy::Off, text).is_empty());
        assert!(query_answer(Osc52Policy::CopyPaste, None).is_empty());
        assert!(query_answer(Osc52Policy::CopyPaste, Some(vec![0xff, 0xfe])).is_empty());
        let oversized = vec![b'x'; splinterm_protocol::MAX_CLIPBOARD_BYTES + 1];
        assert!(query_answer(Osc52Policy::CopyPaste, Some(oversized)).is_empty());
    }

    #[test]
    fn sets_are_decoded_text_and_the_latest_per_selection_wins() {
        let (hub, wakes) = hub();
        hub.set(ClipboardSelection::Clipboard, "aGk=");
        hub.set(ClipboardSelection::Primary, "cA==");
        hub.set(ClipboardSelection::Clipboard, "Ynll");
        // Not base64, not UTF-8, or empty: dropped.
        hub.set(ClipboardSelection::Clipboard, "!!");
        hub.set(ClipboardSelection::Clipboard, "//4=");
        hub.set(ClipboardSelection::Clipboard, "");
        assert_eq!(*wakes.0.lock().unwrap(), 3);
        let texts = hub
            .drain()
            .into_iter()
            .map(|request| match request {
                Osc52Request::Set {
                    selection, text, ..
                } => (selection, text),
                _ => panic!("no query was made"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            texts,
            [
                (ClipboardSelection::Primary, "p".to_owned()),
                (ClipboardSelection::Clipboard, "bye".to_owned()),
            ]
        );
        assert!(hub.drain().is_empty());
    }

    #[tokio::test]
    async fn queries_without_a_frontend_or_beyond_the_bound_are_answered_empty() {
        let detached = Osc52Hub::default();
        assert!(detached.query(ClipboardSelection::Clipboard).await.is_err());
        detached.set(ClipboardSelection::Clipboard, "aGk=");
        assert!(detached.drain().is_empty());

        let (hub, _) = hub();
        let first = hub.query(ClipboardSelection::Clipboard);
        let rest = (0..MAX_QUEUED_REQUESTS)
            .map(|_| hub.query(ClipboardSelection::Primary))
            .collect::<Vec<_>>();
        // The oldest query was dropped to keep the bound.
        assert!(first.await.is_err());
        let queued = hub.drain();
        assert_eq!(queued.len(), MAX_QUEUED_REQUESTS);
        for request in queued {
            let Osc52Request::Query { answer, .. } = request else {
                panic!("only queries were made");
            };
            answer.send(b"x".to_vec()).unwrap();
        }
        for receiver in rest {
            assert_eq!(receiver.await.unwrap(), b"x");
        }
    }

    #[test]
    fn mixed_queue_keeps_origin_until_delivery_and_rejects_stale_controllers() {
        let (window, wakes) = hub();
        let splint = SplintId::new();
        let remote_a = EndpointId::remote("alpha").unwrap();
        let remote_b = EndpointId::remote("beta").unwrap();
        let a = window.for_endpoint(remote_a.clone()).for_pane(splint, 1);
        let b = window.for_endpoint(remote_b.clone()).for_pane(splint, 1);
        let local = window.for_pane(splint, 1);
        let clipboard = ClipboardSelection::Clipboard;
        a.set(clipboard, "YQ==");
        b.set(clipboard, "Yg==");
        let _pending = local.query(clipboard);
        let _remote = a.query(clipboard);
        let requests = window.drain();
        assert_eq!(requests.len(), 4);
        assert_eq!(*wakes.0.lock().unwrap(), 4);
        let policies = EndpointOsc52Policies::default();
        let policy = |i: usize, active, pane| {
            Osc52Source::policy(requests[i].source(), policies, active, pane)
        };
        assert_eq!(policy(0, &remote_b, Some((splint, 1))), Osc52Policy::Off);
        assert_eq!(policy(1, &remote_b, Some((splint, 1))), Osc52Policy::Copy);
        assert_eq!(
            policy(2, &EndpointId::Local, Some((splint, 1))),
            Osc52Policy::CopyPaste
        );
        assert_eq!(policy(2, &remote_a, Some((splint, 1))), Osc52Policy::Off);
        assert_eq!(
            policy(3, &EndpointId::Local, Some((splint, 1))),
            Osc52Policy::Off
        );
        assert_eq!(policy(3, &remote_a, Some((splint, 1))), Osc52Policy::Copy);
        assert_eq!(
            policy(2, &EndpointId::Local, Some((splint, 2))),
            Osc52Policy::Off
        );
        assert_eq!(policy(2, &EndpointId::Local, None), Osc52Policy::Off);
        drop(local);
        let _new = window.for_pane(splint, 1);
        assert_eq!(
            policy(2, &EndpointId::Local, Some((splint, 1))),
            Osc52Policy::Off
        );
    }

    #[test]
    fn endpoint_policies_isolate_remote_reads_from_local_clipboard() {
        let policies = EndpointOsc52Policies::default();
        let local = EndpointId::Local;
        let remote = EndpointId::remote("wintermute").unwrap();

        assert_eq!(policies.policy_for(&local), Osc52Policy::CopyPaste);
        assert_eq!(policies.policy_for(&remote), Osc52Policy::Copy);
        assert!(policies.allows_set(&local) && policies.allows_read(&local));
        assert!(policies.allows_set(&remote) && !policies.allows_read(&remote));
        assert_eq!(
            policies.query_answer(&local, Some(b"secret".to_vec())),
            b"secret"
        );
        assert!(
            policies
                .query_answer(&remote, Some(b"secret".to_vec()))
                .is_empty()
        );

        let locked_remote = EndpointOsc52Policies {
            local: Osc52Policy::CopyPaste,
            remote: Osc52Policy::Off,
        };
        assert!(!locked_remote.allows_set(&remote));
        assert!(!locked_remote.allows_read(&remote));
    }
}
