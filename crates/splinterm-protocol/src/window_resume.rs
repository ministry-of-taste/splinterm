//! The sealed resume record a Window carries across its own relaunch during a
//! daemon handoff (Plan 0061 M3.14/M3.15; ADR 0011, "Smooth local client
//! recovery"; 0.4.0 mixed local+remote addendum).
//!
//! Before exec, a Window that received [`crate::ServerFrame::HandoffPrepare`]
//! writes one [`WindowResumeRecord`] into an anonymous memfd and seals it
//! ([`seal_window_resume_record`]) before it acknowledges the frame. When the
//! continuation reports the outcome, the Window replaces its own process
//! image: with the sealed forward client snapshot after an adoption, or with
//! the installed `<prefix>/splinterm` after a rollback. The new image finds
//! the record and the continuation socket through two argv flags
//! ([`WINDOW_RESUME_FD_ARGUMENT`] and [`CONTINUATION_FD_ARGUMENT`]), claims
//! both descriptors before any thread exists, reads the record back
//! ([`read_window_resume_record`]), and rebuilds the Window from the daemon's
//! authoritative topology (and reconnects any remote tabs by SSH profile name).
//!
//! The record names topology and endpoint identity only: which Dojos the
//! Window showed, in tab order, which tab was active, which Splint each tab
//! focused, whether each tab is local or names a remote SSH profile, the
//! daemon generation and prepare id it answered, and the Window's application
//! id. It never carries terminal contents, input, clipboard, search,
//! credentials, environment, or consent state (ADR 0011).
//!
//! The record uses one fixed little-endian binary layout per version, never
//! native struct layout or a self-describing encoding.
//!
//! Version 1 ([`WINDOW_RESUME_RECORD_VERSION_V1`], decoded for compatibility;
//! every tab is [`WindowResumeEndpoint::Local`]):
//!
//! | bytes            | field                                                   |
//! |------------------|---------------------------------------------------------|
//! | 0..4             | magic, ASCII `SPWR`                                     |
//! | 4                | version, `1`                                            |
//! | 5                | tab count `n`, `1..=`[`MAX_WINDOW_RESUME_TABS`]         |
//! | 6                | active tab index, below `n`                             |
//! | 7                | application id length `a`, `0..=`[`MAX_WINDOW_RESUME_APP_ID_BYTES`] |
//! | 8..16            | `daemon_generation`, `u64`, nonzero                     |
//! | 16..24           | `prepare_id`, `u64`, nonzero                            |
//! | 24..24+48n       | `n` tabs: Lair id, Dojo id, focused Splint id (16 bytes each; an all-zero focus means none) |
//! | 24+48n..+a       | application id, ASCII `[A-Za-z0-9._-]`                  |
//!
//! Version 2 ([`WINDOW_RESUME_RECORD_VERSION_V2`], written by
//! [`WindowResumeRecord::encode`] and decoded by
//! [`WindowResumeRecord::decode`]):
//!
//! | bytes            | field                                                   |
//! |------------------|---------------------------------------------------------|
//! | 0..4             | magic, ASCII `SPWR`                                     |
//! | 4                | version, `2`                                            |
//! | 5                | tab count `n`, `1..=`[`MAX_WINDOW_RESUME_TABS`]         |
//! | 6                | active tab index, below `n`                             |
//! | 7                | application id length `a`, `0..=`[`MAX_WINDOW_RESUME_APP_ID_BYTES`] |
//! | 8..16            | `daemon_generation`, `u64`, nonzero                     |
//! | 16..24           | `prepare_id`, `u64`, nonzero                            |
//! | 24               | remote profile count `p`, `0..=`[`MAX_WINDOW_RESUME_REMOTE_PROFILES`] |
//! | 25..28           | reserved, zero (`[0, 0, 0]`)                            |
//! | 28..28+50n       | `n` tabs: Lair id (16), Dojo id (16), focused Splint id (16; zero = none), `endpoint_kind: u8` (`0=Local`, `1=Remote`), `profile_index: u8` (`0` for Local, `< p` for Remote) |
//! | after tabs       | `p` deduplicated remote profile entries: `len: u8` (`1..=`[`MAX_WINDOW_RESUME_PROFILE_NAME_BYTES`]) + `len` bytes passing [`crate::usable_remote_profile_name`]; every entry must be referenced by at least one Remote tab |
//! | final `a` bytes  | application id, ASCII `[A-Za-z0-9._-]`                  |
//!
//! [`WindowResumeRecord::decode`] refuses any other length, magic, version,
//! reserved byte, count, index, endpoint kind, a zero generation or prepare
//! id, a nil Lair or Dojo id, a Dojo named twice on the same endpoint, an
//! invalid/duplicate/unreferenced profile name, or an application id outside
//! its alphabet. A new layout takes a new version and new argv flag spellings.

use std::{
    collections::{HashMap, HashSet},
    io,
    os::fd::{AsFd, BorrowedFd, OwnedFd, RawFd},
    str::FromStr,
};

use rustix::{
    fs::{FileType, MemfdFlags, SealFlags, fcntl_add_seals, fcntl_get_seals, fstat, memfd_create},
    io::{Errno, pread, pwrite},
};
use splinterm_core::{DojoId, LairId, SplintId};
use thiserror::Error;
use uuid::Uuid;

/// The first four bytes of every resume record.
pub const WINDOW_RESUME_RECORD_MAGIC: [u8; 4] = *b"SPWR";
/// Legacy v1 layout version (local-only tabs).
pub const WINDOW_RESUME_RECORD_VERSION_V1: u8 = 1;
/// Current v2 layout version (per-tab local/remote endpoint with bounded profile table).
pub const WINDOW_RESUME_RECORD_VERSION_V2: u8 = 2;
/// The layout version this crate writes by default.
pub const WINDOW_RESUME_RECORD_VERSION: u8 = WINDOW_RESUME_RECORD_VERSION_V2;
/// Most tabs one record names: a Window's own tab limit, and the Dojos a
/// handoff decision prompt may name for one Window.
pub const MAX_WINDOW_RESUME_TABS: usize = crate::MAX_HANDOFF_WINDOW_DOJOS;
/// Longest application id a record carries.
pub const MAX_WINDOW_RESUME_APP_ID_BYTES: usize = 255;
/// Most distinct remote SSH profile names one v2 record may reference.
pub const MAX_WINDOW_RESUME_REMOTE_PROFILES: usize = 16;
/// Longest remote SSH profile name one v2 record may carry, in bytes.
pub const MAX_WINDOW_RESUME_PROFILE_NAME_BYTES: usize = crate::MAX_REMOTE_PROFILE_NAME_BYTES;
/// Wire `endpoint_kind` value for a local daemon tab.
pub const WINDOW_RESUME_ENDPOINT_LOCAL: u8 = 0;
/// Wire `endpoint_kind` value for a remote SSH profile tab.
pub const WINDOW_RESUME_ENDPOINT_REMOTE: u8 = 1;

const HEADER_V1_BYTES: usize = 24;
const TAB_V1_BYTES: usize = 48;
const HEADER_V2_BYTES: usize = 28;
const TAB_V2_BYTES: usize = 50;
const MAX_PROFILE_TABLE_BYTES: usize =
    MAX_WINDOW_RESUME_REMOTE_PROFILES * (1 + MAX_WINDOW_RESUME_PROFILE_NAME_BYTES);

/// The largest v1 record: every tab and the longest application id.
pub const MAX_WINDOW_RESUME_RECORD_V1_BYTES: usize =
    HEADER_V1_BYTES + MAX_WINDOW_RESUME_TABS * TAB_V1_BYTES + MAX_WINDOW_RESUME_APP_ID_BYTES;
/// The largest v2 record: every tab, full profile table, and longest application id.
pub const MAX_WINDOW_RESUME_RECORD_BYTES: usize = HEADER_V2_BYTES
    + MAX_WINDOW_RESUME_TABS * TAB_V2_BYTES
    + MAX_PROFILE_TABLE_BYTES
    + MAX_WINDOW_RESUME_APP_ID_BYTES;

const _: () = assert!(MAX_WINDOW_RESUME_TABS <= u8::MAX as usize);
const _: () = assert!(MAX_WINDOW_RESUME_REMOTE_PROFILES <= u8::MAX as usize);
const _: () = assert!(MAX_WINDOW_RESUME_PROFILE_NAME_BYTES <= u8::MAX as usize);
const _: () = assert!(MAX_WINDOW_RESUME_RECORD_V1_BYTES <= 2048);
const _: () = assert!(MAX_WINDOW_RESUME_RECORD_BYTES <= 4096);

/// Seals a resume record must carry: its bytes, size, and seal set can never
/// change again.
pub const REQUIRED_WINDOW_RESUME_SEALS: SealFlags = SealFlags::WRITE
    .union(SealFlags::GROW)
    .union(SealFlags::SHRINK)
    .union(SealFlags::SEAL);

/// Legacy v1 relaunched client resume-record flag.
pub const WINDOW_RESUME_FD_ARGUMENT_V1: &str = "--splinterm-internal-window-resume-fd-v1";
/// Legacy v1 relaunched client continuation flag.
pub const CONTINUATION_FD_ARGUMENT_V1: &str = "--splinterm-internal-continuation-fd-v1";
/// Current v2 relaunched client resume-record flag.
pub const WINDOW_RESUME_FD_ARGUMENT_V2: &str = "--splinterm-internal-window-resume-fd-v2";
/// Current v2 relaunched client continuation flag.
pub const CONTINUATION_FD_ARGUMENT_V2: &str = "--splinterm-internal-continuation-fd-v2";

/// The relaunched client's resume-record flag, spelled
/// `WINDOW_RESUME_FD_ARGUMENT=<fd>` as the first argument, where `<fd>` is the
/// canonical decimal number of the inherited sealed record.
pub const WINDOW_RESUME_FD_ARGUMENT: &str = WINDOW_RESUME_FD_ARGUMENT_V2;
/// The relaunched client's continuation flag, spelled
/// `CONTINUATION_FD_ARGUMENT=<fd>` as the second and last argument, where
/// `<fd>` is the canonical decimal number of the inherited continuation
/// socket.
pub const CONTINUATION_FD_ARGUMENT: &str = CONTINUATION_FD_ARGUMENT_V2;
/// Every argument starting with this is a resume-record activation attempt;
/// only a supported versioned spelling is valid.
pub const WINDOW_RESUME_FD_FAMILY: &str = "--splinterm-internal-window-resume-fd";
/// Every argument starting with this is a continuation activation attempt;
/// only a supported versioned spelling is valid.
pub const CONTINUATION_FD_FAMILY: &str = "--splinterm-internal-continuation-fd";

/// The two v2 activation arguments that follow the program name, in order.
#[must_use]
pub fn window_resume_arguments(resume: RawFd, continuation: RawFd) -> [String; 2] {
    [
        format!("{WINDOW_RESUME_FD_ARGUMENT}={resume}"),
        format!("{CONTINUATION_FD_ARGUMENT}={continuation}"),
    ]
}

/// The two legacy v1 activation arguments that follow the program name, in order.
#[must_use]
pub fn window_resume_arguments_v1(resume: RawFd, continuation: RawFd) -> [String; 2] {
    [
        format!("{WINDOW_RESUME_FD_ARGUMENT_V1}={resume}"),
        format!("{CONTINUATION_FD_ARGUMENT_V1}={continuation}"),
    ]
}

/// Which daemon endpoint owns a resumed tab.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum WindowResumeEndpoint {
    /// This machine's local daemon.
    #[default]
    Local,
    /// A remote daemon identified solely by its validated local SSH profile
    /// name (never credentials, host overrides, or terminal data).
    Remote { profile: String },
}

impl WindowResumeEndpoint {
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    #[must_use]
    pub fn remote_profile(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Remote { profile } => Some(profile.as_str()),
        }
    }
}

/// One tab of the Window, in tab order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowResumeTab {
    pub lair_id: LairId,
    pub dojo_id: DojoId,
    /// The Splint the tab focused, when the Window knew it.
    pub focus: Option<SplintId>,
    /// Which daemon endpoint owns this tab (`Local` for all v1 records).
    pub endpoint: WindowResumeEndpoint,
}

impl WindowResumeTab {
    /// Creates a local-endpoint tab entry.
    #[must_use]
    pub const fn local(lair_id: LairId, dojo_id: DojoId, focus: Option<SplintId>) -> Self {
        Self {
            lair_id,
            dojo_id,
            focus,
            endpoint: WindowResumeEndpoint::Local,
        }
    }

    /// Creates a remote-endpoint tab entry naming one local SSH profile.
    #[must_use]
    pub fn remote(
        profile: impl Into<String>,
        lair_id: LairId,
        dojo_id: DojoId,
        focus: Option<SplintId>,
    ) -> Self {
        Self {
            lair_id,
            dojo_id,
            focus,
            endpoint: WindowResumeEndpoint::Remote {
                profile: profile.into(),
            },
        }
    }
}

/// One Window's resume record; see the module documentation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowResumeRecord {
    /// Generation of the daemon that sent the prepare frame.
    pub daemon_generation: u64,
    /// The prepare frame's id, as the acknowledgement echoed it.
    pub prepare_id: u64,
    /// Index of the active tab in `tabs`.
    pub active: usize,
    /// The Window's tabs in order, at least one.
    pub tabs: Vec<WindowResumeTab>,
    /// The Window's application id when it was not the default.
    pub app_id: Option<String>,
}

/// Why bytes or a descriptor are not a resume record.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum WindowResumeError {
    #[error("window resume record is {0} bytes, not a valid record length")]
    Length(usize),
    #[error("window resume record has the wrong magic")]
    Magic,
    #[error("window resume record version {0} is not supported")]
    Version(u8),
    #[error("window resume record has nonzero reserved header bytes")]
    Reserved,
    #[error("window resume record names {0} tabs")]
    TabCount(usize),
    #[error("window resume record's active tab is out of range")]
    ActiveTab,
    #[error("window resume record names daemon generation or prepare id zero")]
    Zero,
    #[error("window resume record names a nil Lair or Dojo id")]
    NilIdentity,
    #[error("window resume record names one Dojo twice on the same endpoint")]
    DuplicateDojo,
    #[error("window resume record names unsupported endpoint kind {0}")]
    EndpointKind(u8),
    #[error("window resume record names {0} remote profiles, exceeding the limit")]
    ProfileCount(usize),
    #[error("window resume record names an out-of-range or mismatched profile index {0}")]
    ProfileIndex(u8),
    #[error("window resume record carries an invalid, duplicate, or unreferenced remote profile")]
    ProfileName,
    #[error("window resume record v1 cannot encode remote tabs")]
    RemoteInV1,
    #[error("window resume record's application id is invalid")]
    AppId,
    #[error("window resume descriptor is not a bounded sealed regular file")]
    Descriptor,
    #[error("window resume descriptor cannot be read: {0}")]
    Io(Errno),
}

fn id_bytes(id: impl std::fmt::Display) -> [u8; 16] {
    // The identifiers are UUIDs whose canonical text is their only public
    // spelling; this crate owns neither type's constructor.
    Uuid::parse_str(&id.to_string())
        .map(Uuid::into_bytes)
        .expect("Splinterm identifiers are UUIDs")
}

fn id_from_bytes<T: FromStr>(bytes: &[u8]) -> Option<T> {
    let bytes: [u8; 16] = bytes.try_into().ok()?;
    T::from_str(&Uuid::from_bytes(bytes).to_string()).ok()
}

/// Whether `value` may be carried as an application id.
#[must_use]
pub fn valid_app_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_WINDOW_RESUME_APP_ID_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

impl WindowResumeRecord {
    /// Checks every bound [`Self::decode`] enforces.
    ///
    /// # Errors
    /// The first bound the record breaks.
    pub fn validate(&self) -> Result<(), WindowResumeError> {
        if !(1..=MAX_WINDOW_RESUME_TABS).contains(&self.tabs.len()) {
            return Err(WindowResumeError::TabCount(self.tabs.len()));
        }
        if self.active >= self.tabs.len() {
            return Err(WindowResumeError::ActiveTab);
        }
        if self.daemon_generation == 0 || self.prepare_id == 0 {
            return Err(WindowResumeError::Zero);
        }
        let mut seen = HashSet::with_capacity(self.tabs.len());
        let mut profiles = HashSet::new();
        for tab in &self.tabs {
            if id_bytes(tab.lair_id) == [0; 16] || id_bytes(tab.dojo_id) == [0; 16] {
                return Err(WindowResumeError::NilIdentity);
            }
            if let WindowResumeEndpoint::Remote { profile } = &tab.endpoint {
                if !crate::usable_remote_profile_name(profile) {
                    return Err(WindowResumeError::ProfileName);
                }
                profiles.insert(profile.as_str());
                if profiles.len() > MAX_WINDOW_RESUME_REMOTE_PROFILES {
                    return Err(WindowResumeError::ProfileCount(profiles.len()));
                }
            }
            if !seen.insert((&tab.endpoint, tab.dojo_id)) {
                return Err(WindowResumeError::DuplicateDojo);
            }
        }
        if self
            .app_id
            .as_deref()
            .is_some_and(|app_id| !valid_app_id(app_id))
        {
            return Err(WindowResumeError::AppId);
        }
        Ok(())
    }

    /// Encodes the record in the current v2 layout.
    ///
    /// # Errors
    /// Refuses a record [`Self::validate`] refuses.
    pub fn encode(&self) -> Result<Vec<u8>, WindowResumeError> {
        self.encode_v2()
    }

    /// Encodes the record in the v2 layout, deduplicating remote profile names
    /// in first-seen tab order.
    ///
    /// # Errors
    /// Refuses a record [`Self::validate`] refuses.
    pub fn encode_v2(&self) -> Result<Vec<u8>, WindowResumeError> {
        self.validate()?;
        let app_id = self.app_id.as_deref().unwrap_or_default().as_bytes();
        let mut profile_indices: HashMap<&str, u8> = HashMap::new();
        let mut profiles: Vec<&str> = Vec::new();
        for tab in &self.tabs {
            if let WindowResumeEndpoint::Remote { profile } = &tab.endpoint
                && !profile_indices.contains_key(profile.as_str())
            {
                let index = u8::try_from(profiles.len())
                    .map_err(|_| WindowResumeError::ProfileCount(profiles.len() + 1))?;
                profile_indices.insert(profile.as_str(), index);
                profiles.push(profile.as_str());
            }
        }
        let profile_table_bytes: usize = profiles.iter().map(|name| 1 + name.len()).sum();
        let total_len =
            HEADER_V2_BYTES + self.tabs.len() * TAB_V2_BYTES + profile_table_bytes + app_id.len();
        let mut bytes = Vec::with_capacity(total_len);
        bytes.extend_from_slice(&WINDOW_RESUME_RECORD_MAGIC);
        bytes.push(WINDOW_RESUME_RECORD_VERSION_V2);
        bytes.push(
            u8::try_from(self.tabs.len())
                .map_err(|_| WindowResumeError::TabCount(self.tabs.len()))?,
        );
        bytes.push(u8::try_from(self.active).map_err(|_| WindowResumeError::ActiveTab)?);
        bytes.push(u8::try_from(app_id.len()).map_err(|_| WindowResumeError::AppId)?);
        bytes.extend_from_slice(&self.daemon_generation.to_le_bytes());
        bytes.extend_from_slice(&self.prepare_id.to_le_bytes());
        bytes.push(
            u8::try_from(profiles.len())
                .map_err(|_| WindowResumeError::ProfileCount(profiles.len()))?,
        );
        bytes.extend_from_slice(&[0_u8; 3]);
        for tab in &self.tabs {
            bytes.extend_from_slice(&id_bytes(tab.lair_id));
            bytes.extend_from_slice(&id_bytes(tab.dojo_id));
            bytes.extend_from_slice(&tab.focus.map_or([0; 16], id_bytes));
            match &tab.endpoint {
                WindowResumeEndpoint::Local => {
                    bytes.push(WINDOW_RESUME_ENDPOINT_LOCAL);
                    bytes.push(0);
                }
                WindowResumeEndpoint::Remote { profile } => {
                    let index = profile_indices[profile.as_str()];
                    bytes.push(WINDOW_RESUME_ENDPOINT_REMOTE);
                    bytes.push(index);
                }
            }
        }
        for profile in &profiles {
            let length = u8::try_from(profile.len()).map_err(|_| WindowResumeError::ProfileName)?;
            bytes.push(length);
            bytes.extend_from_slice(profile.as_bytes());
        }
        bytes.extend_from_slice(app_id);
        debug_assert_eq!(bytes.len(), total_len);
        Ok(bytes)
    }

    /// Encodes a local-only record in the legacy v1 layout.
    ///
    /// # Errors
    /// Refuses a record [`Self::validate`] refuses, or one containing any
    /// remote tab.
    pub fn encode_v1(&self) -> Result<Vec<u8>, WindowResumeError> {
        self.validate()?;
        if self.tabs.iter().any(|tab| !tab.endpoint.is_local()) {
            return Err(WindowResumeError::RemoteInV1);
        }
        let app_id = self.app_id.as_deref().unwrap_or_default().as_bytes();
        let mut bytes =
            Vec::with_capacity(HEADER_V1_BYTES + self.tabs.len() * TAB_V1_BYTES + app_id.len());
        bytes.extend_from_slice(&WINDOW_RESUME_RECORD_MAGIC);
        bytes.push(WINDOW_RESUME_RECORD_VERSION_V1);
        bytes.push(
            u8::try_from(self.tabs.len())
                .map_err(|_| WindowResumeError::TabCount(self.tabs.len()))?,
        );
        bytes.push(u8::try_from(self.active).map_err(|_| WindowResumeError::ActiveTab)?);
        bytes.push(u8::try_from(app_id.len()).map_err(|_| WindowResumeError::AppId)?);
        bytes.extend_from_slice(&self.daemon_generation.to_le_bytes());
        bytes.extend_from_slice(&self.prepare_id.to_le_bytes());
        for tab in &self.tabs {
            bytes.extend_from_slice(&id_bytes(tab.lair_id));
            bytes.extend_from_slice(&id_bytes(tab.dojo_id));
            bytes.extend_from_slice(&tab.focus.map_or([0; 16], id_bytes));
        }
        bytes.extend_from_slice(app_id);
        Ok(bytes)
    }

    /// Decodes exactly one v1 or v2 record.
    ///
    /// # Errors
    /// Refuses everything the module documentation lists.
    pub fn decode(bytes: &[u8]) -> Result<Self, WindowResumeError> {
        if bytes.len() < HEADER_V1_BYTES || bytes.len() > MAX_WINDOW_RESUME_RECORD_BYTES {
            return Err(WindowResumeError::Length(bytes.len()));
        }
        if bytes[..4] != WINDOW_RESUME_RECORD_MAGIC {
            return Err(WindowResumeError::Magic);
        }
        match bytes[4] {
            WINDOW_RESUME_RECORD_VERSION_V1 => Self::decode_v1(bytes),
            WINDOW_RESUME_RECORD_VERSION_V2 => Self::decode_v2(bytes),
            other => Err(WindowResumeError::Version(other)),
        }
    }

    fn decode_v1(bytes: &[u8]) -> Result<Self, WindowResumeError> {
        if bytes.len() > MAX_WINDOW_RESUME_RECORD_V1_BYTES {
            return Err(WindowResumeError::Length(bytes.len()));
        }
        let count = usize::from(bytes[5]);
        let active = usize::from(bytes[6]);
        let app_id_length = usize::from(bytes[7]);
        if !(1..=MAX_WINDOW_RESUME_TABS).contains(&count) {
            return Err(WindowResumeError::TabCount(count));
        }
        if bytes.len() != HEADER_V1_BYTES + count * TAB_V1_BYTES + app_id_length {
            return Err(WindowResumeError::Length(bytes.len()));
        }
        let mut tabs = Vec::with_capacity(count);
        for entry in bytes[HEADER_V1_BYTES..HEADER_V1_BYTES + count * TAB_V1_BYTES]
            .chunks_exact(TAB_V1_BYTES)
        {
            if entry[..16] == [0; 16] || entry[16..32] == [0; 16] {
                return Err(WindowResumeError::NilIdentity);
            }
            let invalid = || WindowResumeError::NilIdentity;
            tabs.push(WindowResumeTab {
                lair_id: id_from_bytes(&entry[..16]).ok_or_else(invalid)?,
                dojo_id: id_from_bytes(&entry[16..32]).ok_or_else(invalid)?,
                focus: if entry[32..] == [0; 16] {
                    None
                } else {
                    Some(id_from_bytes(&entry[32..]).ok_or_else(invalid)?)
                },
                endpoint: WindowResumeEndpoint::Local,
            });
        }
        let app_id = decode_app_id(
            &bytes[HEADER_V1_BYTES + count * TAB_V1_BYTES..],
            app_id_length,
        )?;
        let record = Self {
            daemon_generation: read_u64_le(bytes, 8),
            prepare_id: read_u64_le(bytes, 16),
            active,
            tabs,
            app_id,
        };
        record.validate()?;
        Ok(record)
    }

    fn decode_v2(bytes: &[u8]) -> Result<Self, WindowResumeError> {
        if bytes.len() < HEADER_V2_BYTES {
            return Err(WindowResumeError::Length(bytes.len()));
        }
        let count = usize::from(bytes[5]);
        let active = usize::from(bytes[6]);
        let app_id_length = usize::from(bytes[7]);
        let profile_count = usize::from(bytes[24]);
        if bytes[25..28] != [0, 0, 0] {
            return Err(WindowResumeError::Reserved);
        }
        if !(1..=MAX_WINDOW_RESUME_TABS).contains(&count) {
            return Err(WindowResumeError::TabCount(count));
        }
        if profile_count > MAX_WINDOW_RESUME_REMOTE_PROFILES {
            return Err(WindowResumeError::ProfileCount(profile_count));
        }
        let tabs_end = HEADER_V2_BYTES + count * TAB_V2_BYTES;
        if bytes.len() < tabs_end {
            return Err(WindowResumeError::Length(bytes.len()));
        }

        // Parse the bounded deduplicated profile table first so each Remote tab
        // resolves its profile name in one pass.
        let mut cursor = tabs_end;
        let mut profiles = Vec::with_capacity(profile_count);
        let mut seen_profiles = HashSet::with_capacity(profile_count);
        for _ in 0..profile_count {
            let Some(&raw_len) = bytes.get(cursor) else {
                return Err(WindowResumeError::Length(bytes.len()));
            };
            cursor += 1;
            let len = usize::from(raw_len);
            if !(1..=MAX_WINDOW_RESUME_PROFILE_NAME_BYTES).contains(&len) {
                return Err(WindowResumeError::ProfileName);
            }
            let Some(name_bytes) = bytes.get(cursor..cursor + len) else {
                return Err(WindowResumeError::Length(bytes.len()));
            };
            cursor += len;
            let name =
                std::str::from_utf8(name_bytes).map_err(|_| WindowResumeError::ProfileName)?;
            if !crate::usable_remote_profile_name(name) || !seen_profiles.insert(name) {
                return Err(WindowResumeError::ProfileName);
            }
            profiles.push(name.to_owned());
        }

        if bytes.len() != cursor + app_id_length {
            return Err(WindowResumeError::Length(bytes.len()));
        }

        let mut profile_used = vec![false; profile_count];
        let mut tabs = Vec::with_capacity(count);
        for entry in bytes[HEADER_V2_BYTES..tabs_end].chunks_exact(TAB_V2_BYTES) {
            if entry[..16] == [0; 16] || entry[16..32] == [0; 16] {
                return Err(WindowResumeError::NilIdentity);
            }
            let invalid = || WindowResumeError::NilIdentity;
            let endpoint_kind = entry[48];
            let profile_index = entry[49];
            let endpoint = match endpoint_kind {
                WINDOW_RESUME_ENDPOINT_LOCAL => {
                    if profile_index != 0 {
                        return Err(WindowResumeError::ProfileIndex(profile_index));
                    }
                    WindowResumeEndpoint::Local
                }
                WINDOW_RESUME_ENDPOINT_REMOTE => {
                    let index = usize::from(profile_index);
                    let Some(profile) = profiles.get(index) else {
                        return Err(WindowResumeError::ProfileIndex(profile_index));
                    };
                    profile_used[index] = true;
                    WindowResumeEndpoint::Remote {
                        profile: profile.clone(),
                    }
                }
                other => return Err(WindowResumeError::EndpointKind(other)),
            };
            tabs.push(WindowResumeTab {
                lair_id: id_from_bytes(&entry[..16]).ok_or_else(invalid)?,
                dojo_id: id_from_bytes(&entry[16..32]).ok_or_else(invalid)?,
                focus: if entry[32..48] == [0; 16] {
                    None
                } else {
                    Some(id_from_bytes(&entry[32..48]).ok_or_else(invalid)?)
                },
                endpoint,
            });
        }

        if profile_used.iter().any(|used| !*used) {
            return Err(WindowResumeError::ProfileName);
        }

        let app_id = decode_app_id(&bytes[cursor..], app_id_length)?;
        let record = Self {
            daemon_generation: read_u64_le(bytes, 8),
            prepare_id: read_u64_le(bytes, 16),
            active,
            tabs,
            app_id,
        };
        record.validate()?;
        Ok(record)
    }
}

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    let mut value = [0_u8; 8];
    value.copy_from_slice(&bytes[offset..offset + 8]);
    u64::from_le_bytes(value)
}

fn decode_app_id(raw: &[u8], expected_len: usize) -> Result<Option<String>, WindowResumeError> {
    if expected_len == 0 {
        return Ok(None);
    }
    let text = std::str::from_utf8(raw).map_err(|_| WindowResumeError::AppId)?;
    Ok(Some(text.to_owned()))
}

/// Writes `record` into a new close-on-exec memfd and seals it immutable.
///
/// # Errors
/// Refuses an invalid record, and reports any memfd failure.
pub fn seal_window_resume_record(record: &WindowResumeRecord) -> io::Result<OwnedFd> {
    let bytes = record
        .encode()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let memfd = memfd_create(
        "splinterm-window-resume",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?;
    let mut written = 0_usize;
    while written < bytes.len() {
        let offset = u64::try_from(written).map_err(io::Error::other)?;
        let count = pwrite(&memfd, &bytes[written..], offset)?;
        if count == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        written += count;
    }
    fcntl_add_seals(&memfd, REQUIRED_WINDOW_RESUME_SEALS)?;
    let sealed = fcntl_get_seals(&memfd)?;
    if u64::try_from(fstat(&memfd)?.st_size).ok() != u64::try_from(bytes.len()).ok()
        || !sealed.contains(REQUIRED_WINDOW_RESUME_SEALS)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "sealed window resume record does not hold exactly its encoding",
        ));
    }
    Ok(memfd)
}

/// Reads one record back from a sealed descriptor, without moving its offset.
///
/// # Errors
/// Refuses a descriptor that is not a nonempty sealed regular file within
/// [`MAX_WINDOW_RESUME_RECORD_BYTES`], a read failure, and an invalid record.
pub fn read_window_resume_record(
    descriptor: BorrowedFd<'_>,
) -> Result<WindowResumeRecord, WindowResumeError> {
    let stat = fstat(descriptor).map_err(WindowResumeError::Io)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(WindowResumeError::Descriptor);
    }
    let size = usize::try_from(stat.st_size)
        .ok()
        .filter(|size| (1..=MAX_WINDOW_RESUME_RECORD_BYTES).contains(size))
        .ok_or(WindowResumeError::Descriptor)?;
    let seals = match fcntl_get_seals(descriptor) {
        Ok(seals) => seals,
        // Files without sealing support report EINVAL.
        Err(Errno::INVAL) => return Err(WindowResumeError::Descriptor),
        Err(error) => return Err(WindowResumeError::Io(error)),
    };
    if !seals.contains(REQUIRED_WINDOW_RESUME_SEALS) {
        return Err(WindowResumeError::Descriptor);
    }
    let mut bytes = vec![0_u8; size];
    let mut read = 0_usize;
    while read < size {
        let offset = u64::try_from(read).map_err(|_| WindowResumeError::Descriptor)?;
        let count = pread(descriptor, &mut bytes[read..], offset).map_err(WindowResumeError::Io)?;
        if count == 0 {
            return Err(WindowResumeError::Descriptor);
        }
        read += count;
    }
    let end = u64::try_from(size).map_err(|_| WindowResumeError::Descriptor)?;
    if pread(descriptor, &mut [0_u8; 1], end).map_err(WindowResumeError::Io)? != 0 {
        return Err(WindowResumeError::Descriptor);
    }
    WindowResumeRecord::decode(&bytes)
}

/// Whether `descriptor` already carries every required seal; for tests and
/// diagnostics.
#[must_use]
pub fn is_sealed_window_resume(descriptor: impl AsFd) -> bool {
    fcntl_get_seals(descriptor).is_ok_and(|seals| seals.contains(REQUIRED_WINDOW_RESUME_SEALS))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(focus: bool) -> WindowResumeTab {
        WindowResumeTab::local(LairId::new(), DojoId::new(), focus.then(SplintId::new))
    }

    fn remote_tab(profile: &str, focus: bool) -> WindowResumeTab {
        WindowResumeTab::remote(
            profile,
            LairId::new(),
            DojoId::new(),
            focus.then(SplintId::new),
        )
    }

    fn record(tabs: usize) -> WindowResumeRecord {
        WindowResumeRecord {
            daemon_generation: 4,
            prepare_id: 9,
            active: tabs - 1,
            tabs: (0..tabs).map(|index| tab(index % 2 == 0)).collect(),
            app_id: Some("org.omarchy.screensaver".to_owned()),
        }
    }

    #[test]
    fn v2_records_round_trip_at_every_bound_including_max_profiles() {
        for tabs in [1, 2, MAX_WINDOW_RESUME_TABS] {
            let original = record(tabs);
            let bytes = original.encode().unwrap();
            assert_eq!(
                bytes.len(),
                HEADER_V2_BYTES + tabs * TAB_V2_BYTES + "org.omarchy.screensaver".len()
            );
            assert_eq!(WindowResumeRecord::decode(&bytes).unwrap(), original);
        }

        // Fill all 32 tabs across 16 max-length distinct remote profiles + max app_id.
        let mut longest_tabs = Vec::with_capacity(MAX_WINDOW_RESUME_TABS);
        for index in 0..MAX_WINDOW_RESUME_TABS {
            let profile_index = index % MAX_WINDOW_RESUME_REMOTE_PROFILES;
            let prefix = format!("p{profile_index:02}-");
            let profile = format!(
                "{prefix}{}",
                "x".repeat(MAX_WINDOW_RESUME_PROFILE_NAME_BYTES - prefix.len())
            );
            assert_eq!(profile.len(), MAX_WINDOW_RESUME_PROFILE_NAME_BYTES);
            longest_tabs.push(remote_tab(&profile, index % 2 == 0));
        }
        let longest = WindowResumeRecord {
            daemon_generation: 42,
            prepare_id: 99,
            active: MAX_WINDOW_RESUME_TABS - 1,
            tabs: longest_tabs,
            app_id: Some("a".repeat(MAX_WINDOW_RESUME_APP_ID_BYTES)),
        };
        let bytes = longest.encode().unwrap();
        assert_eq!(bytes.len(), MAX_WINDOW_RESUME_RECORD_BYTES);
        assert_eq!(WindowResumeRecord::decode(&bytes).unwrap(), longest);

        let mut plain = record(3);
        plain.app_id = None;
        assert_eq!(
            WindowResumeRecord::decode(&plain.encode().unwrap()).unwrap(),
            plain
        );
    }

    #[test]
    fn v1_records_still_decode_as_local_and_refuse_remote_tabs() {
        let original = record(3);
        let v1_bytes = original.encode_v1().unwrap();
        assert_eq!(v1_bytes[4], WINDOW_RESUME_RECORD_VERSION_V1);
        assert_eq!(
            v1_bytes.len(),
            HEADER_V1_BYTES + 3 * TAB_V1_BYTES + "org.omarchy.screensaver".len()
        );
        assert_eq!(WindowResumeRecord::decode(&v1_bytes).unwrap(), original);

        let mixed = WindowResumeRecord {
            daemon_generation: 2,
            prepare_id: 3,
            active: 1,
            tabs: vec![tab(true), remote_tab("prod-1", false)],
            app_id: None,
        };
        assert_eq!(mixed.encode_v1(), Err(WindowResumeError::RemoteInV1));
    }

    #[test]
    fn mixed_local_and_remote_tabs_deduplicate_profiles_and_allow_cross_endpoint_dojo_ids() {
        let shared_dojo = DojoId::new();
        let shared_lair = LairId::new();
        let original = WindowResumeRecord {
            daemon_generation: 7,
            prepare_id: 11,
            active: 2,
            tabs: vec![
                WindowResumeTab::local(shared_lair, shared_dojo, None),
                WindowResumeTab::remote("alpha", shared_lair, shared_dojo, Some(SplintId::new())),
                WindowResumeTab::remote("beta", LairId::new(), DojoId::new(), None),
                WindowResumeTab::remote("alpha", LairId::new(), DojoId::new(), None),
            ],
            app_id: Some("splinterm".to_owned()),
        };
        let bytes = original.encode().unwrap();
        assert_eq!(bytes[4], WINDOW_RESUME_RECORD_VERSION_V2);
        assert_eq!(bytes[24], 2, "two distinct profiles: alpha, beta");
        assert_eq!(WindowResumeRecord::decode(&bytes).unwrap(), original);

        // Same Dojo on the same remote profile is still rejected.
        let mut duplicate_remote = original;
        duplicate_remote.tabs[3].dojo_id = shared_dojo;
        assert_eq!(
            duplicate_remote.encode(),
            Err(WindowResumeError::DuplicateDojo)
        );
    }

    #[test]
    fn v1_and_v2_wire_layouts_are_fixed() {
        let lair = LairId::from_str("00000000-0000-4000-8000-000000000001").unwrap();
        let dojo = DojoId::from_str("00000000-0000-4000-8000-000000000002").unwrap();
        let local_only = WindowResumeRecord {
            daemon_generation: 0x0102,
            prepare_id: 7,
            active: 0,
            tabs: vec![WindowResumeTab::local(lair, dojo, None)],
            app_id: Some("x".to_owned()),
        };
        let v1 = local_only.encode_v1().unwrap();
        assert_eq!(&v1[..8], &[b'S', b'P', b'W', b'R', 1, 1, 0, 1]);
        assert_eq!(&v1[8..16], &[2, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&v1[16..24], &[7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(v1[24 + 15], 1);
        assert_eq!(v1[40 + 15], 2);
        assert_eq!(&v1[56..72], &[0; 16]);
        assert_eq!(&v1[72..], b"x");

        let remote_only = WindowResumeRecord {
            daemon_generation: 0x0102,
            prepare_id: 7,
            active: 0,
            tabs: vec![WindowResumeTab::remote("box", lair, dojo, None)],
            app_id: Some("x".to_owned()),
        };
        let v2 = remote_only.encode().unwrap();
        assert_eq!(&v2[..8], &[b'S', b'P', b'W', b'R', 2, 1, 0, 1]);
        assert_eq!(&v2[8..16], &[2, 1, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&v2[16..24], &[7, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&v2[24..28], &[1, 0, 0, 0]);
        assert_eq!(v2[28 + 15], 1);
        assert_eq!(v2[44 + 15], 2);
        assert_eq!(&v2[60..76], &[0; 16]);
        assert_eq!(&v2[76..78], &[WINDOW_RESUME_ENDPOINT_REMOTE, 0]);
        assert_eq!(&v2[78..82], &[3, b'b', b'o', b'x']);
        assert_eq!(&v2[82..], b"x");
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "covers malformed v1 and v2 record mutations together"
    )]
    fn malformed_v1_and_v2_records_are_refused() {
        let valid = WindowResumeRecord {
            daemon_generation: 4,
            prepare_id: 9,
            active: 0,
            tabs: vec![tab(true), remote_tab("prod", false)],
            app_id: Some("org.omarchy.screensaver".to_owned()),
        }
        .encode()
        .unwrap();
        let mutate = |index: usize, value: u8| {
            let mut bytes = valid.clone();
            bytes[index] = value;
            WindowResumeRecord::decode(&bytes)
        };
        assert_eq!(mutate(0, b'X'), Err(WindowResumeError::Magic));
        assert_eq!(mutate(4, 3), Err(WindowResumeError::Version(3)));
        assert_eq!(mutate(4, 0), Err(WindowResumeError::Version(0)));
        assert_eq!(mutate(5, 0), Err(WindowResumeError::TabCount(0)));
        assert_eq!(mutate(5, 33), Err(WindowResumeError::TabCount(33)));
        assert!(matches!(mutate(5, 3), Err(WindowResumeError::Length(_))));
        assert_eq!(mutate(6, 2), Err(WindowResumeError::ActiveTab));
        assert!(matches!(mutate(7, 0), Err(WindowResumeError::Length(_))));
        assert_eq!(mutate(24, 17), Err(WindowResumeError::ProfileCount(17)));
        assert_eq!(mutate(25, 1), Err(WindowResumeError::Reserved));
        assert_eq!(mutate(26, 1), Err(WindowResumeError::Reserved));
        assert_eq!(mutate(27, 1), Err(WindowResumeError::Reserved));
        // Local tab (index 0) cannot have nonzero profile_index or unknown endpoint_kind.
        assert_eq!(mutate(28 + 48, 2), Err(WindowResumeError::EndpointKind(2)));
        assert_eq!(mutate(28 + 49, 1), Err(WindowResumeError::ProfileIndex(1)));
        // Remote tab (index 1) out-of-range profile_index.
        assert_eq!(
            mutate(28 + TAB_V2_BYTES + 49, 1),
            Err(WindowResumeError::ProfileIndex(1))
        );
        // Changing remote tab to Local leaves profile 0 unreferenced.
        let mut unreferenced = valid.clone();
        unreferenced[28 + TAB_V2_BYTES + 48] = WINDOW_RESUME_ENDPOINT_LOCAL;
        unreferenced[28 + TAB_V2_BYTES + 49] = 0;
        assert_eq!(
            WindowResumeRecord::decode(&unreferenced),
            Err(WindowResumeError::ProfileName)
        );
        // Invalid profile name bytes (leading '-' or space).
        let profile_offset = HEADER_V2_BYTES + 2 * TAB_V2_BYTES;
        let mut dash_profile = valid.clone();
        dash_profile[profile_offset + 1] = b'-';
        assert_eq!(
            WindowResumeRecord::decode(&dash_profile),
            Err(WindowResumeError::ProfileName)
        );
        let mut space_profile = valid.clone();
        space_profile[profile_offset + 2] = b' ';
        assert_eq!(
            WindowResumeRecord::decode(&space_profile),
            Err(WindowResumeError::ProfileName)
        );

        // Duplicate profile entries in v2 table are rejected.
        let mut dup_profile = WindowResumeRecord {
            daemon_generation: 4,
            prepare_id: 9,
            active: 0,
            tabs: vec![remote_tab("aa", false), remote_tab("bb", false)],
            app_id: None,
        }
        .encode()
        .unwrap();
        let table_start = HEADER_V2_BYTES + 2 * TAB_V2_BYTES;
        // Overwrite "bb" with "aa".
        dup_profile[table_start + 4] = b'a';
        dup_profile[table_start + 5] = b'a';
        assert_eq!(
            WindowResumeRecord::decode(&dup_profile),
            Err(WindowResumeError::ProfileName)
        );

        let mut truncated = valid.clone();
        truncated.pop();
        assert!(matches!(
            WindowResumeRecord::decode(&truncated),
            Err(WindowResumeError::Length(_))
        ));
        let mut trailing = valid.clone();
        trailing.push(b'x');
        assert!(matches!(
            WindowResumeRecord::decode(&trailing),
            Err(WindowResumeError::Length(_))
        ));
        assert!(matches!(
            WindowResumeRecord::decode(&[]),
            Err(WindowResumeError::Length(0))
        ));
        let mut zero_generation = valid.clone();
        zero_generation[8..16].fill(0);
        assert_eq!(
            WindowResumeRecord::decode(&zero_generation),
            Err(WindowResumeError::Zero)
        );
        let mut zero_prepare = valid.clone();
        zero_prepare[16..24].fill(0);
        assert_eq!(
            WindowResumeRecord::decode(&zero_prepare),
            Err(WindowResumeError::Zero)
        );
        let mut nil_dojo = valid.clone();
        nil_dojo[HEADER_V2_BYTES + 16..HEADER_V2_BYTES + 32].fill(0);
        assert_eq!(
            WindowResumeRecord::decode(&nil_dojo),
            Err(WindowResumeError::NilIdentity)
        );
        let mut bad_app_id = valid.clone();
        let last = bad_app_id.len() - 1;
        bad_app_id[last] = b'/';
        assert_eq!(
            WindowResumeRecord::decode(&bad_app_id),
            Err(WindowResumeError::AppId)
        );

        // V1 duplicate Dojo and nil identity remain refused.
        let valid_v1 = record(2).encode_v1().unwrap();
        let mut dup_v1 = valid_v1.clone();
        let first_dojo = dup_v1[40..56].to_vec();
        dup_v1[88..104].copy_from_slice(&first_dojo);
        assert_eq!(
            WindowResumeRecord::decode(&dup_v1),
            Err(WindowResumeError::DuplicateDojo)
        );
    }

    #[test]
    fn invalid_records_are_never_encoded() {
        let mut empty = record(1);
        empty.tabs.clear();
        assert_eq!(empty.encode(), Err(WindowResumeError::TabCount(0)));
        let mut many = record(1);
        many.tabs = (0..=MAX_WINDOW_RESUME_TABS).map(|_| tab(false)).collect();
        assert_eq!(
            many.encode(),
            Err(WindowResumeError::TabCount(MAX_WINDOW_RESUME_TABS + 1))
        );
        let mut active = record(2);
        active.active = 2;
        assert_eq!(active.encode(), Err(WindowResumeError::ActiveTab));
        let mut twice = record(2);
        twice.tabs[1].dojo_id = twice.tabs[0].dojo_id;
        assert_eq!(twice.encode(), Err(WindowResumeError::DuplicateDojo));
        let mut generation = record(1);
        generation.daemon_generation = 0;
        assert_eq!(generation.encode(), Err(WindowResumeError::Zero));
        for app_id in ["", "with space", "slash/id", &"a".repeat(256)] {
            let mut bad = record(1);
            bad.app_id = Some(app_id.to_owned());
            assert_eq!(bad.encode(), Err(WindowResumeError::AppId), "{app_id:?}");
        }
        for profile in [
            "",
            "-oProxyCommand=bad",
            "user@host",
            "bad space",
            "bad/path",
            &"p".repeat(MAX_WINDOW_RESUME_PROFILE_NAME_BYTES + 1),
        ] {
            let bad = WindowResumeRecord {
                daemon_generation: 1,
                prepare_id: 1,
                active: 0,
                tabs: vec![remote_tab(profile, false)],
                app_id: None,
            };
            assert_eq!(
                bad.encode(),
                Err(WindowResumeError::ProfileName),
                "{profile:?}"
            );
        }
        let too_many_profiles = WindowResumeRecord {
            daemon_generation: 1,
            prepare_id: 1,
            active: 0,
            tabs: (0..=MAX_WINDOW_RESUME_REMOTE_PROFILES)
                .map(|index| remote_tab(&format!("host-{index}"), false))
                .collect(),
            app_id: None,
        };
        assert_eq!(
            too_many_profiles.encode(),
            Err(WindowResumeError::ProfileCount(
                MAX_WINDOW_RESUME_REMOTE_PROFILES + 1
            ))
        );
    }

    #[test]
    fn sealed_records_read_back_and_unsealed_or_foreign_descriptors_are_refused() {
        let original = WindowResumeRecord {
            daemon_generation: 4,
            prepare_id: 9,
            active: 1,
            tabs: vec![tab(true), remote_tab("staging", false), tab(false)],
            app_id: Some("org.omarchy.screensaver".to_owned()),
        };
        let sealed = seal_window_resume_record(&original).unwrap();
        assert!(is_sealed_window_resume(&sealed));
        assert_eq!(read_window_resume_record(sealed.as_fd()).unwrap(), original);
        assert!(
            rustix::io::fcntl_getfd(&sealed)
                .unwrap()
                .contains(rustix::io::FdFlags::CLOEXEC)
        );
        // The record is immutable.
        assert!(rustix::io::write(&sealed, b"x").is_err());

        let unsealed =
            memfd_create("unsealed", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        let bytes = original.encode().unwrap();
        assert_eq!(pwrite(&unsealed, &bytes, 0).unwrap(), bytes.len());
        assert_eq!(
            read_window_resume_record(unsealed.as_fd()),
            Err(WindowResumeError::Descriptor)
        );
        let empty = memfd_create("empty", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        fcntl_add_seals(&empty, REQUIRED_WINDOW_RESUME_SEALS).unwrap();
        assert_eq!(
            read_window_resume_record(empty.as_fd()),
            Err(WindowResumeError::Descriptor)
        );
        let oversized =
            memfd_create("oversized", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        let big = vec![0_u8; MAX_WINDOW_RESUME_RECORD_BYTES + 1];
        assert_eq!(pwrite(&oversized, &big, 0).unwrap(), big.len());
        fcntl_add_seals(&oversized, REQUIRED_WINDOW_RESUME_SEALS).unwrap();
        assert_eq!(
            read_window_resume_record(oversized.as_fd()),
            Err(WindowResumeError::Descriptor)
        );
        let garbage =
            memfd_create("garbage", MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING).unwrap();
        assert_eq!(
            pwrite(&garbage, b"not a record at all, 24+", 0).unwrap(),
            24
        );
        fcntl_add_seals(&garbage, REQUIRED_WINDOW_RESUME_SEALS).unwrap();
        assert_eq!(
            read_window_resume_record(garbage.as_fd()),
            Err(WindowResumeError::Magic)
        );
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(
            read_window_resume_record(socket.as_fd()),
            Err(WindowResumeError::Descriptor)
        );
        let (reader, _writer) = io::pipe().unwrap();
        assert_eq!(
            read_window_resume_record(reader.as_fd()),
            Err(WindowResumeError::Descriptor)
        );
    }

    #[test]
    fn activation_arguments_have_explicit_v1_and_v2_spellings() {
        assert_eq!(
            window_resume_arguments(5, 9),
            [
                "--splinterm-internal-window-resume-fd-v2=5".to_owned(),
                "--splinterm-internal-continuation-fd-v2=9".to_owned(),
            ]
        );
        assert_eq!(
            window_resume_arguments_v1(5, 9),
            [
                "--splinterm-internal-window-resume-fd-v1=5".to_owned(),
                "--splinterm-internal-continuation-fd-v1=9".to_owned(),
            ]
        );
        assert!(WINDOW_RESUME_FD_ARGUMENT.starts_with(WINDOW_RESUME_FD_FAMILY));
        assert!(CONTINUATION_FD_ARGUMENT.starts_with(CONTINUATION_FD_FAMILY));
        assert!(WINDOW_RESUME_FD_ARGUMENT_V1.starts_with(WINDOW_RESUME_FD_FAMILY));
        assert!(CONTINUATION_FD_ARGUMENT_V1.starts_with(CONTINUATION_FD_FAMILY));
    }
}
