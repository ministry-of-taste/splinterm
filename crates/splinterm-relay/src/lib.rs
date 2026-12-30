#![forbid(unsafe_code)]

//! Byte-transparent, bounded stdio transport for one local Splinterm socket.

use std::{
    collections::HashMap,
    env,
    fs::File,
    future::Future,
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{
            fs::{FileExt, FileTypeExt, MetadataExt, PermissionsExt},
            net::UnixStream as StdUnixStream,
        },
    },
    path::{Component, Path, PathBuf},
    sync::{Mutex, mpsc as std_mpsc},
    thread,
};

use anyhow::{Context, Result, bail};
use rustix::fs::{SealFlags, fcntl_get_seals};
use splinterm_graphical_relay::{
    ChannelKind, FairData, FairDataChannel, Frame as GraphicalFrame, MAX_CHANNEL_QUEUED_BYTES,
    MAX_DATA_BYTES, MAX_IMAGE_TRANSFERS_PER_DAEMON, MAX_LOGICAL_CHANNELS, MAX_TOTAL_CHANNELS,
    MAX_VERSION, MIN_VERSION, VERSION_V2, fair_data_queue, highest_common_version,
    read_client_hello, read_frame_versioned as read_graphical_frame_versioned,
    write_data_frame_versioned as write_graphical_data_frame_versioned,
    write_frame_versioned as write_graphical_frame_versioned, write_server_hello_ack,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{UnixStream, unix::OwnedReadHalf, unix::OwnedWriteHalf},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

const COPY_BUFFER_BYTES: usize = 16 * 1024;

/// Seals that make a memfd's bytes immutable: the set splinterd applies to
/// the sealed executable snapshots a live upgrade runs (ADR 0011).
const IMMUTABLE_SEALS: SealFlags = SealFlags::WRITE
    .union(SealFlags::GROW)
    .union(SealFlags::SHRINK)
    .union(SealFlags::SEAL);

const COMPARE_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SocketIdentity {
    device: u64,
    inode: u64,
}

/// Resolves exactly one configured daemon socket.
///
/// # Errors
///
/// Returns an error when neither `SPLINTERM_SOCKET` nor `XDG_RUNTIME_DIR` is set.
pub fn socket_path() -> Result<PathBuf> {
    if let Some(path) = env::var_os("SPLINTERM_SOCKET") {
        return Ok(path.into());
    }
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .context("XDG_RUNTIME_DIR is unset; set SPLINTERM_SOCKET explicitly")?;
    Ok(runtime.join("splinterm/splinterd.sock"))
}

/// Derives the adjacent daemon's binary image-content socket path from its
/// control socket path (matching `splinterm_protocol::image_content_socket_path`).
#[must_use]
pub fn image_socket_path(control_socket: &Path) -> PathBuf {
    let mut name = control_socket.as_os_str().to_os_string();
    name.push(".content");
    PathBuf::from(name)
}

fn validate_socket_path(path: &Path) -> Result<SocketIdentity> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        bail!("daemon socket path must be absolute and normalized");
    }
    let parent = path
        .parent()
        .context("daemon socket path does not have a parent directory")?;
    let canonical_parent = parent
        .canonicalize()
        .context("cannot canonicalize daemon socket directory")?;
    if canonical_parent != parent {
        bail!("daemon socket directory must not contain symlinks");
    }
    let effective_uid = rustix::process::geteuid().as_raw();
    let parent_metadata = parent
        .symlink_metadata()
        .context("cannot inspect daemon socket directory")?;
    if !parent_metadata.file_type().is_dir()
        || parent_metadata.uid() != effective_uid
        || parent_metadata.permissions().mode() & 0o077 != 0
    {
        bail!("daemon socket directory must be owner-only and owned by the current user");
    }
    let metadata = path
        .symlink_metadata()
        .context("cannot inspect daemon socket endpoint")?;
    if !metadata.file_type().is_socket()
        || metadata.uid() != effective_uid
        || metadata.permissions().mode() & 0o777 != 0o600
    {
        bail!("daemon endpoint must be an owner-only Unix socket owned by the current user");
    }
    Ok(SocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[derive(Debug)]
struct ValidatedConnection {
    stream: UnixStream,
    peer_pidfd: OwnedFd,
}

fn peer_exited(pidfd: &OwnedFd) -> Result<bool> {
    let mut descriptor = [nix::poll::PollFd::new(
        pidfd.as_fd(),
        nix::poll::PollFlags::POLLIN,
    )];
    nix::poll::poll(&mut descriptor, nix::poll::PollTimeout::ZERO)
        .context("cannot inspect daemon peer lifetime")?;
    Ok(descriptor[0].any().unwrap_or(true))
}

async fn connect_validated_for(
    path: &Path,
    expected_peer: &Path,
    verified: &VerifiedDaemonCopy,
) -> Result<ValidatedConnection> {
    let before = validate_socket_path(path)?;
    let stream = UnixStream::connect(path)
        .await
        .context("cannot connect to the validated daemon socket")?;
    let effective_uid = rustix::process::geteuid().as_raw();
    let peer = stream
        .peer_cred()
        .context("cannot inspect daemon socket peer credentials")?;
    if peer.uid() != effective_uid {
        bail!("daemon socket peer is not owned by the current user");
    }
    let peer_pidfd = nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerPidfd)
        .context("cannot bind daemon socket peer to a pidfd")?;
    if peer_exited(&peer_pidfd)? {
        bail!("daemon socket peer exited during validation");
    }
    let peer_pid = peer
        .pid()
        .context("daemon socket peer PID is unavailable")?;
    let peer_executable = File::open(format!("/proc/{peer_pid}/exe"))
        .context("cannot open daemon socket peer executable")?;
    let expected_executable = File::open(expected_peer)
        .context("cannot open the expected adjacent splinterd executable")?;
    if !runs_adjacent_daemon(peer_executable, expected_executable, verified)? {
        bail!("daemon socket peer is not the exact adjacent splinterd executable");
    }
    if peer_exited(&peer_pidfd)? {
        bail!("daemon socket peer exited during executable validation");
    }
    if validate_socket_path(path)? != before {
        bail!("daemon socket endpoint changed while connecting");
    }
    Ok(ValidatedConnection { stream, peer_pidfd })
}

/// Connects once to a strictly validated adjacent `splinterd` process.
///
/// # Errors
///
/// Returns an error when path metadata, connected peer credentials/executable,
/// or the post-connect endpoint identity does not match the owner-only contract.
async fn connect_validated(
    path: &Path,
    verified: &VerifiedDaemonCopy,
) -> Result<ValidatedConnection> {
    let current = env::current_exe().context("cannot resolve the relay executable")?;
    connect_validated_for(path, &current.with_file_name("splinterd"), verified).await
}

/// The one sealed daemon copy this relay process has already compared with
/// the adjacent `splinterd`.
///
/// A graphical relay validates the daemon again for every channel. The entry
/// holds both compared files open, so neither inode can be freed and name
/// another file while remembered. The copy's seals keep its bytes fixed; the
/// adjacent file's length and change time are part of the match, so a
/// package that replaces or rewrites `splinterd` mid-session is compared
/// again.
#[derive(Debug, Default)]
struct VerifiedDaemonCopy {
    entry: Mutex<Option<VerifiedEntry>>,
}

#[derive(Debug)]
struct VerifiedEntry {
    #[cfg_attr(not(test), allow(dead_code, reason = "held open to pin the inode"))]
    held_copy: File,
    #[cfg_attr(not(test), allow(dead_code, reason = "held open to pin the inode"))]
    held_expected: File,
    copy: SocketIdentity,
    expected: ExpectedIdentity,
}

/// The adjacent `splinterd` as compared: its inode, and the length and
/// change time that any write to that inode updates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ExpectedIdentity {
    file: SocketIdentity,
    length: u64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

fn file_identity(metadata: &std::fs::Metadata) -> SocketIdentity {
    SocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

fn expected_identity(metadata: &std::fs::Metadata) -> ExpectedIdentity {
    ExpectedIdentity {
        file: file_identity(metadata),
        length: metadata.len(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

/// Whether the daemon peer runs the adjacent `splinterd`: the same file, or a
/// sealed in-memory copy of exactly its bytes. A verified live upgrade runs the
/// latter (ADR 0011), so its `/proc/<pid>/exe` is never the package file.
///
/// The copy proves what the same-file check proves: the peer executes the
/// installed daemon's code. Any other image, including an unsealed or partly
/// sealed copy, or the previous build after a package upgrade, is refused.
fn runs_adjacent_daemon(peer: File, expected: File, verified: &VerifiedDaemonCopy) -> Result<bool> {
    let peer_metadata = peer
        .metadata()
        .context("cannot inspect daemon socket peer executable")?;
    let expected_metadata = expected
        .metadata()
        .context("cannot inspect the expected splinterd executable")?;
    if !peer_metadata.is_file() || !expected_metadata.is_file() {
        return Ok(false);
    }
    let copy = file_identity(&peer_metadata);
    let expected_identity = expected_identity(&expected_metadata);
    if copy == expected_identity.file {
        return Ok(true);
    }
    let mut remembered = verified
        .entry
        .lock()
        .map_err(|_| anyhow::anyhow!("daemon identity cache is poisoned"))?;
    if remembered
        .as_ref()
        .is_some_and(|entry| entry.copy == copy && entry.expected == expected_identity)
    {
        return Ok(true);
    }
    // Only a memfd carries seals; any other file answers with an error or
    // without the immutable set.
    let Ok(seals) = fcntl_get_seals(&peer) else {
        return Ok(false);
    };
    if !seals.contains(IMMUTABLE_SEALS) || peer_metadata.len() != expected_metadata.len() {
        return Ok(false);
    }
    if !same_bytes(&peer, &expected, expected_metadata.len())? {
        return Ok(false);
    }
    *remembered = Some(VerifiedEntry {
        held_copy: peer,
        held_expected: expected,
        copy,
        expected: expected_identity,
    });
    Ok(true)
}

/// Compares two files of `length` bytes from offset zero.
fn same_bytes(left: &File, right: &File, length: u64) -> Result<bool> {
    let mut left_buffer = vec![0_u8; COMPARE_CHUNK_BYTES];
    let mut right_buffer = vec![0_u8; COMPARE_CHUNK_BYTES];
    let mut offset = 0_u64;
    while offset < length {
        let remaining = usize::try_from(length - offset).unwrap_or(usize::MAX);
        let count = remaining.min(COMPARE_CHUNK_BYTES);
        left.read_exact_at(&mut left_buffer[..count], offset)
            .context("cannot read daemon socket peer executable")?;
        right
            .read_exact_at(&mut right_buffer[..count], offset)
            .context("cannot read the expected splinterd executable")?;
        if left_buffer[..count] != right_buffer[..count] {
            return Ok(false);
        }
        offset += u64::try_from(count).unwrap_or(u64::MAX);
    }
    Ok(true)
}

async fn copy_bounded<R, W>(reader: &mut R, writer: &mut W) -> std::io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = Box::new([0_u8; COPY_BUFFER_BYTES]);
    let mut copied = 0_u64;
    loop {
        let count = reader.read(buffer.as_mut_slice()).await?;
        if count == 0 {
            writer.shutdown().await?;
            return Ok(copied);
        }
        writer.write_all(&buffer[..count]).await?;
        copied = copied.saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
    }
}

/// Relays opaque bytes between separate input/output streams and one socket.
///
/// Input EOF half-closes only the socket write side and continues draining
/// daemon output. Daemon EOF cancels any blocked input read by dropping the
/// upstream future. No frame bytes are parsed or rewritten.
///
/// # Errors
///
/// Returns the first transport error from either direction.
pub async fn relay_streams<R, W>(input: R, output: W, stream: UnixStream) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let (mut daemon_reader, mut daemon_writer) = stream.into_split();
    let mut input = input;
    let mut output = output;
    let upstream = copy_bounded(&mut input, &mut daemon_writer);
    let downstream = copy_bounded(&mut daemon_reader, &mut output);
    tokio::pin!(upstream);
    tokio::pin!(downstream);

    tokio::select! {
        result = &mut upstream => {
            result.context("stdin-to-daemon relay failed")?;
            downstream.await.context("daemon-to-stdout relay failed")?;
        }
        result = &mut downstream => {
            result.context("daemon-to-stdout relay failed")?;
        }
    }
    Ok(())
}

fn copy_bounded_blocking<R, W>(reader: &mut R, writer: &mut W) -> std::io::Result<u64>
where
    R: std::io::Read,
    W: std::io::Write,
{
    let mut buffer = Box::new([0_u8; COPY_BUFFER_BYTES]);
    let mut copied = 0_u64;
    loop {
        let count = reader.read(buffer.as_mut_slice())?;
        if count == 0 {
            writer.flush()?;
            return Ok(copied);
        }
        writer.write_all(&buffer[..count])?;
        writer.flush()?;
        copied = copied.saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
    }
}

#[derive(Clone, Copy)]
enum CompletedDirection {
    Upstream,
    Downstream,
    Peer,
}

fn relay_process_stdio(stream: StdUnixStream, peer_pidfd: OwnedFd) -> Result<()> {
    let mut upstream_socket = stream
        .try_clone()
        .context("cannot duplicate relay socket")?;
    let (completed_tx, completed_rx) = std_mpsc::channel();
    let upstream_tx = completed_tx.clone();
    thread::spawn(move || {
        let result = copy_bounded_blocking(&mut std::io::stdin().lock(), &mut upstream_socket)
            .and_then(|copied| {
                upstream_socket.shutdown(Shutdown::Write)?;
                Ok(copied)
            });
        let _ = upstream_tx.send((CompletedDirection::Upstream, result));
    });
    let downstream_tx = completed_tx.clone();
    thread::spawn(move || {
        let result = copy_bounded_blocking(&mut &stream, &mut std::io::stdout().lock());
        let _ = downstream_tx.send((CompletedDirection::Downstream, result));
    });
    thread::spawn(move || {
        let mut descriptor = [nix::poll::PollFd::new(
            peer_pidfd.as_fd(),
            nix::poll::PollFlags::POLLIN,
        )];
        let result = nix::poll::poll(&mut descriptor, nix::poll::PollTimeout::NONE)
            .map(|_| 0_u64)
            .map_err(std::io::Error::from);
        let _ = completed_tx.send((CompletedDirection::Peer, result));
    });

    let (direction, result) = completed_rx
        .recv()
        .context("relay worker exited without reporting completion")?;
    result.context(match direction {
        CompletedDirection::Upstream => "stdin-to-daemon relay failed",
        CompletedDirection::Downstream => "daemon-to-stdout relay failed",
        CompletedDirection::Peer => "daemon peer monitor failed",
    })?;
    if matches!(direction, CompletedDirection::Upstream) {
        let (_, downstream) = completed_rx
            .recv()
            .context("daemon-to-stdout relay worker did not complete")?;
        downstream.context("daemon-to-stdout relay failed")?;
    }
    Ok(())
}

/// Connects to the configured socket and relays process stdin/stdout.
///
/// # Errors
///
/// Returns an error when socket validation, connection, or transport fails.
pub async fn run_stdio() -> Result<()> {
    let path = socket_path()?;
    let connection = connect_validated(&path, &VerifiedDaemonCopy::default()).await?;
    let stream = connection
        .stream
        .into_std()
        .context("cannot convert the validated daemon socket")?;
    stream
        .set_nonblocking(false)
        .context("cannot configure the relay socket")?;
    tokio::task::spawn_blocking(move || relay_process_stdio(stream, connection.peer_pidfd))
        .await
        .context("relay coordinator task failed")?
}

const CHANNEL_QUEUE_FRAMES: usize = MAX_CHANNEL_QUEUED_BYTES / MAX_DATA_BYTES;
const CONTROL_QUEUE_FRAMES: usize = MAX_TOTAL_CHANNELS * 2 + 16;

#[derive(Debug)]
enum ChannelCommand {
    Data(Vec<u8>),
    HalfClose,
    Close,
}

#[derive(Debug)]
enum GraphicalEvent {
    ChannelFinished(u32),
    DaemonExited,
    SessionFailure(String),
}

#[derive(Debug)]
enum ScheduledOutput {
    Control(GraphicalFrame),
    Data(FairData),
}

#[derive(Debug)]
struct ActiveChannel {
    kind: ChannelKind,
    commands: mpsc::Sender<ChannelCommand>,
    cancellation: CancellationToken,
}

#[derive(Debug)]
struct ChannelOutput {
    control: mpsc::Sender<GraphicalFrame>,
    data: FairDataChannel,
    events: mpsc::Sender<GraphicalEvent>,
}

fn bounded_reason(error: &anyhow::Error) -> String {
    let reason = format!("{error:#}");
    let reason: String = reason
        .chars()
        .filter(|character| character.is_ascii() && !character.is_control())
        .take(1024)
        .collect();
    if reason.is_empty() {
        "graphical relay channel failed".to_owned()
    } else {
        reason
    }
}

async fn monitor_daemon_peer(
    peer_pidfd: OwnedFd,
    cancellation: CancellationToken,
    events: mpsc::Sender<GraphicalEvent>,
) {
    let descriptor = match tokio::io::unix::AsyncFd::new(peer_pidfd) {
        Ok(descriptor) => descriptor,
        Err(error) => {
            let _ = events
                .send(GraphicalEvent::SessionFailure(format!(
                    "cannot monitor daemon peer: {error}"
                )))
                .await;
            return;
        }
    };
    tokio::select! {
        () = cancellation.cancelled() => {}
        result = descriptor.readable() => {
            match result {
                Ok(_) => { let _ = events.send(GraphicalEvent::DaemonExited).await; }
                Err(error) => {
                    let _ = events.send(GraphicalEvent::SessionFailure(format!(
                        "daemon peer monitor failed: {error}"
                    ))).await;
                }
            }
        }
    }
}

async fn apply_channel_command(
    command: Option<ChannelCommand>,
    upstream_open: &mut bool,
    daemon_writer: &mut OwnedWriteHalf,
    events: &mpsc::Sender<GraphicalEvent>,
) -> bool {
    match command {
        Some(ChannelCommand::Data(bytes)) if *upstream_open => {
            daemon_writer.write_all(&bytes).await.is_ok()
        }
        Some(ChannelCommand::Data(_)) => {
            let _ = events
                .send(GraphicalEvent::SessionFailure(
                    "data followed a logical channel half-close".to_owned(),
                ))
                .await;
            false
        }
        Some(ChannelCommand::HalfClose) if *upstream_open => {
            *upstream_open = false;
            daemon_writer.shutdown().await.is_ok()
        }
        Some(ChannelCommand::HalfClose) => {
            let _ = events
                .send(GraphicalEvent::SessionFailure(
                    "logical channel was half-closed twice".to_owned(),
                ))
                .await;
            false
        }
        Some(ChannelCommand::Close) | None => false,
    }
}

async fn run_graphical_channel(
    channel_id: u32,
    daemon_reader: OwnedReadHalf,
    daemon_writer: OwnedWriteHalf,
    mut commands: mpsc::Receiver<ChannelCommand>,
    output: ChannelOutput,
    cancellation: CancellationToken,
) {
    // Both pumps are scoped here: either direction ending drops the other future,
    // including a blocked write, before any potentially blocked output drain.
    {
        let events = &output.events;
        let upstream = async move {
            let mut daemon_writer = daemon_writer;
            let mut upstream_open = true;
            loop {
                if !apply_channel_command(
                    commands.recv().await,
                    &mut upstream_open,
                    &mut daemon_writer,
                    events,
                )
                .await
                {
                    break;
                }
            }
        };
        let downstream = async {
            let mut daemon_reader = daemon_reader;
            let mut read_buffer = vec![0_u8; MAX_DATA_BYTES];
            loop {
                let Ok(permit) = output.data.reserve().await else {
                    break;
                };
                match daemon_reader.read(&mut read_buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(count) => {
                        if permit.send(read_buffer[..count].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => {}
            () = upstream => {}
            () = downstream => {}
        }
    }
    tokio::select! {
        biased;
        () = cancellation.cancelled() => { output.data.discard(); }
        () = async {
            let _ = output.data.drain().await;
            let _ = output.control.send(GraphicalFrame::CloseChannel { channel_id }).await;
        } => {}
    }
    cancellation.cancel();
    let _ = output
        .events
        .send(GraphicalEvent::ChannelFinished(channel_id))
        .await;
}

async fn run_graphical_input_reader<R>(
    mut input: R,
    version: u16,
    input_tx: mpsc::Sender<Result<Option<GraphicalFrame>>>,
    cancellation: CancellationToken,
) where
    R: AsyncRead + Unpin,
{
    loop {
        let frame = tokio::select! {
            () = cancellation.cancelled() => return,
            frame = read_graphical_frame_versioned(&mut input, version) => frame,
        };
        let terminal = !matches!(frame, Ok(Some(_)));
        let sent = tokio::select! {
            () = cancellation.cancelled() => return,
            sent = input_tx.send(frame) => sent,
        };
        if sent.is_err() || terminal {
            return;
        }
    }
}

#[cfg(test)]
async fn run_graphical_streams_with_connector<R, W, C, F>(
    input: R,
    output: W,
    connector: C,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    C: Fn() -> F,
    F: Future<Output = Result<ValidatedConnection>>,
{
    run_graphical_streams_with_connectors(
        input,
        output,
        MIN_VERSION,
        MAX_VERSION,
        connector,
        || {
            std::future::ready(Err(anyhow::anyhow!(
                "image socket connector is unavailable"
            )))
        },
    )
    .await
}

#[allow(
    clippy::too_many_lines,
    reason = "the bounded coordinator keeps one explicit session state machine"
)]
async fn run_graphical_streams_with_connectors<R, W, CC, CF, IC, IF>(
    mut input: R,
    mut output: W,
    min_version: u16,
    max_version: u16,
    control_connector: CC,
    image_connector: IC,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
    CC: Fn() -> CF,
    CF: Future<Output = Result<ValidatedConnection>>,
    IC: Fn() -> IF,
    IF: Future<Output = Result<ValidatedConnection>>,
{
    let Some((client_min, client_max)) = read_client_hello(&mut input).await? else {
        bail!("graphical relay input closed before Hello");
    };
    let Some(version) = highest_common_version(client_min, client_max, min_version, max_version)
    else {
        let _ = write_graphical_frame_versioned(
            &mut output,
            max_version,
            &GraphicalFrame::SessionError {
                reason: "graphical relay version is incompatible".to_owned(),
            },
        )
        .await;
        bail!("graphical relay version is incompatible");
    };
    write_server_hello_ack(&mut output, version).await?;

    let cancellation = CancellationToken::new();
    let input_cancellation = cancellation.clone();
    let (input_tx, mut input_rx) = mpsc::channel(1);
    let input_reader = tokio::spawn(run_graphical_input_reader(
        input,
        version,
        input_tx,
        input_cancellation,
    ));
    let (control_tx, mut control_rx) = mpsc::channel::<GraphicalFrame>(CONTROL_QUEUE_FRAMES);
    let (data_tx, mut data_rx) = fair_data_queue();
    let (event_tx, mut event_rx) = mpsc::channel::<GraphicalEvent>(MAX_TOTAL_CHANNELS * 2 + 1);
    let writer_events = event_tx.clone();
    let writer = tokio::spawn(async move {
        let mut control_open = true;
        let mut data_open = true;
        while control_open || data_open {
            let scheduled = tokio::select! {
                biased;
                frame = control_rx.recv(), if control_open => if let Some(frame) = frame {
                    Some(ScheduledOutput::Control(frame))
                } else {
                    control_open = false;
                    None
                },
                data = data_rx.recv(), if data_open => if let Some(data) = data {
                    Some(ScheduledOutput::Data(data))
                } else {
                    data_open = false;
                    None
                },
            };
            let Some(scheduled) = scheduled else {
                continue;
            };
            let result = match &scheduled {
                ScheduledOutput::Control(frame) => {
                    write_graphical_frame_versioned(&mut output, version, frame).await
                }
                ScheduledOutput::Data(data) => {
                    write_graphical_data_frame_versioned(
                        &mut output,
                        version,
                        data.channel_id(),
                        data.bytes(),
                    )
                    .await
                }
            };
            if let Err(error) = result {
                let _ = writer_events
                    .send(GraphicalEvent::SessionFailure(format!(
                        "graphical relay output failed: {error}"
                    )))
                    .await;
                return;
            }
        }
        let _ = output.shutdown().await;
    });

    let mut channels = HashMap::<u32, ActiveChannel>::new();
    let mut active_logical_channels = 0_usize;
    let mut active_image_channels = 0_usize;
    let mut last_channel_id = 0_u32;
    let mut terminal_error = None;
    loop {
        tokio::select! {
            event = event_rx.recv() => match event {
                Some(GraphicalEvent::ChannelFinished(channel_id)) => {
                    if let Some(channel) = channels.remove(&channel_id) {
                        match channel.kind {
                            ChannelKind::Logical => {
                                active_logical_channels = active_logical_channels.saturating_sub(1);
                            }
                            ChannelKind::Image => {
                                active_image_channels = active_image_channels.saturating_sub(1);
                            }
                        }
                    }
                }
                Some(GraphicalEvent::DaemonExited) => {
                    terminal_error = Some("validated splinterd process exited".to_owned());
                    break;
                }
                Some(GraphicalEvent::SessionFailure(reason)) => {
                    terminal_error = Some(reason);
                    break;
                }
                None => {
                    terminal_error = Some("graphical relay coordinator stopped".to_owned());
                    break;
                }
            },
            frame = input_rx.recv() => {
                let frame = match frame {
                    Some(Ok(Some(frame))) => frame,
                    Some(Ok(None)) => break,
                    Some(Err(error)) => {
                        terminal_error = Some(bounded_reason(&error));
                        break;
                    }
                    None => {
                        terminal_error = Some("graphical relay input reader stopped".to_owned());
                        break;
                    }
                };
                match frame {
                    GraphicalFrame::OpenChannel { channel_id }
                    | GraphicalFrame::OpenImageChannel { channel_id } => {
                        let kind = if matches!(frame, GraphicalFrame::OpenImageChannel { .. }) {
                            if version < VERSION_V2 {
                                terminal_error = Some("image channels require SPGR v2".to_owned());
                                break;
                            }
                            ChannelKind::Image
                        } else {
                            ChannelKind::Logical
                        };
                        if channel_id <= last_channel_id {
                            terminal_error = Some(
                                "graphical relay channel IDs must increase without reuse".to_owned(),
                            );
                            break;
                        }
                        last_channel_id = channel_id;
                        // Never block this coordinator on physical-output backpressure;
                        // it must remain able to process close and session-failure events.
                        let limit_reason = match kind {
                            ChannelKind::Logical if active_logical_channels >= MAX_LOGICAL_CHANNELS => {
                                Some("graphical relay logical channel limit reached")
                            }
                            ChannelKind::Image if active_image_channels >= MAX_IMAGE_TRANSFERS_PER_DAEMON => {
                                Some("graphical relay image channel limit reached")
                            }
                            _ => None,
                        };
                        if let Some(reason) = limit_reason {
                            if control_tx.try_send(GraphicalFrame::ChannelRejected {
                                channel_id,
                                reason: reason.to_owned(),
                            }).is_err() {
                                terminal_error = Some("graphical relay output queue closed or full".to_owned());
                                break;
                            }
                            continue;
                        }
                        let connection = match kind {
                            ChannelKind::Logical => control_connector().await,
                            ChannelKind::Image => image_connector().await,
                        };
                        match connection {
                            Ok(connection) => {
                                let channel_cancellation = cancellation.child_token();
                                let (commands, command_rx) =
                                    mpsc::channel(CHANNEL_QUEUE_FRAMES);
                                let (daemon_reader, daemon_writer) = connection.stream.into_split();
                                channels.insert(channel_id, ActiveChannel {
                                    kind,
                                    commands,
                                    cancellation: channel_cancellation.clone(),
                                });
                                match kind {
                                    ChannelKind::Logical => {
                                        active_logical_channels += 1;
                                    }
                                    ChannelKind::Image => {
                                        active_image_channels += 1;
                                    }
                                }
                                // Queue the admission acknowledgement before either channel task
                                // can emit data or a daemon-lifetime failure.
                                if control_tx
                                    .try_send(GraphicalFrame::ChannelOpened { channel_id })
                                    .is_err()
                                {
                                    terminal_error = Some("graphical relay output queue closed or full".to_owned());
                                    break;
                                }
                                tokio::spawn(monitor_daemon_peer(
                                    connection.peer_pidfd,
                                    channel_cancellation.clone(),
                                    event_tx.clone(),
                                ));
                                tokio::spawn(run_graphical_channel(
                                    channel_id,
                                    daemon_reader,
                                    daemon_writer,
                                    command_rx,
                                    ChannelOutput {
                                        control: control_tx.clone(),
                                        data: data_tx.channel(channel_id),
                                        events: event_tx.clone(),
                                    },
                                    channel_cancellation,
                                ));
                            }
                            Err(error) => {
                                if control_tx.try_send(GraphicalFrame::ChannelRejected {
                                    channel_id,
                                    reason: bounded_reason(&error),
                                }).is_err() {
                                    terminal_error = Some("graphical relay output queue closed or full".to_owned());
                                    break;
                                }
                            }
                        }
                    }
                    GraphicalFrame::Data { channel_id, bytes } => {
                        let Some(channel) = channels.get(&channel_id) else {
                            terminal_error = Some("data targeted an unknown logical channel".to_owned());
                            break;
                        };
                        if channel.commands.try_send(ChannelCommand::Data(bytes)).is_err() {
                            terminal_error = Some(
                                "logical channel input queue exceeded its byte bound".to_owned(),
                            );
                            break;
                        }
                    }
                    GraphicalFrame::HalfClose { channel_id } => {
                        if let Some(channel) = channels.get(&channel_id) {
                            if channel.commands.try_send(ChannelCommand::HalfClose).is_err() {
                                terminal_error = Some(
                                    "logical channel input queue exceeded its byte bound".to_owned(),
                                );
                                break;
                            }
                        } else if channel_id > last_channel_id {
                            terminal_error = Some("half-close targeted an unknown logical channel".to_owned());
                            break;
                        }
                    }
                    GraphicalFrame::CloseChannel { channel_id } => {
                        if let Some(channel) = channels.get(&channel_id) {
                            // Keep admission charged until the pumps release their socket.
                            let _ = channel.commands.try_send(ChannelCommand::Close);
                            channel.cancellation.cancel();
                        } else if channel_id > last_channel_id {
                            terminal_error = Some("close targeted an unknown logical channel".to_owned());
                            break;
                        }
                        // A local close can cross channel-local daemon EOF after the
                        // relay has already retired the same monotonically issued ID.
                        // Treat that close as idempotent without accepting data or a
                        // half-close for any retired or unknown channel.
                    }
                    GraphicalFrame::KeepalivePing { nonce } => {
                        if version < VERSION_V2 {
                            terminal_error = Some("keepalive requires SPGR v2".to_owned());
                            break;
                        }
                        if control_tx
                            .try_send(GraphicalFrame::KeepalivePong { nonce })
                            .is_err()
                        {
                            terminal_error = Some("graphical relay output queue closed or full".to_owned());
                            break;
                        }
                    }
                    GraphicalFrame::Hello
                    | GraphicalFrame::HelloAck
                    | GraphicalFrame::ChannelOpened { .. }
                    | GraphicalFrame::ChannelRejected { .. }
                    | GraphicalFrame::KeepalivePong { .. }
                    | GraphicalFrame::SessionError { .. } => {
                        terminal_error = Some("client sent an invalid graphical relay frame".to_owned());
                        break;
                    }
                }
            }
        }
    }

    if let Some(reason) = terminal_error {
        let _ = control_tx.try_send(GraphicalFrame::SessionError { reason });
    }
    cancellation.cancel();
    drop(input_rx);
    let _ = input_reader.await;
    for channel in channels.into_values() {
        channel.cancellation.cancel();
    }
    drop(control_tx);
    drop(data_tx);
    let mut writer = writer;
    tokio::select! {
        result = &mut writer => result.context("graphical relay writer task failed")?,
        () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
            writer.abort();
            let _ = writer.await;
        }
    }
    Ok(())
}

/// Runs the bounded graphical multiplexer over process stdin/stdout.
///
/// # Errors
///
/// Returns an error for invalid outer framing, socket validation failure, daemon
/// death, or stdio transport failure.
pub async fn run_graphical_stdio() -> Result<()> {
    let control_path = socket_path()?;
    let image_path = image_socket_path(&control_path);
    let verified = VerifiedDaemonCopy::default();
    run_graphical_streams_with_connectors(
        tokio::io::stdin(),
        tokio::io::stdout(),
        MIN_VERSION,
        MAX_VERSION,
        || connect_validated(&control_path, &verified),
        || connect_validated(&image_path, &verified),
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        fs,
        os::unix::fs::PermissionsExt,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixListener,
        time,
    };

    use splinterm_graphical_relay::{
        ClientMultiplexer, VERSION_V1, read_frame as read_graphical_frame, write_client_hello,
        write_frame as write_graphical_frame,
    };

    use super::*;

    #[tokio::test]
    async fn graphical_channel_half_close_preserves_order_and_drains_daemon_reply() {
        time::timeout(Duration::from_secs(2), async {
            let (stream, mut daemon) = UnixStream::pair().unwrap();
            let (reader, writer) = stream.into_split();
            let (commands, command_rx) = mpsc::channel(CHANNEL_QUEUE_FRAMES);
            commands
                .send(ChannelCommand::Data(b"first".to_vec()))
                .await
                .unwrap();
            commands
                .send(ChannelCommand::Data(b"second".to_vec()))
                .await
                .unwrap();
            commands.send(ChannelCommand::HalfClose).await.unwrap();
            let (control, mut control_rx) = mpsc::channel(1);
            let (events, mut event_rx) = mpsc::channel(1);
            let (data, mut data_rx) = fair_data_queue();
            let task = tokio::spawn(run_graphical_channel(
                1,
                reader,
                writer,
                command_rx,
                ChannelOutput {
                    control,
                    data: data.channel(1),
                    events,
                },
                CancellationToken::new(),
            ));
            let mut request = Vec::new();
            daemon.read_to_end(&mut request).await.unwrap();
            assert_eq!(request, b"firstsecond");
            daemon.write_all(b"reply").await.unwrap();
            daemon.shutdown().await.unwrap();
            let reply = data_rx.recv().await.unwrap();
            assert_eq!(reply.bytes(), b"reply");
            assert!(matches!(
                control_rx.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            drop(reply);
            assert_eq!(
                control_rx.recv().await,
                Some(GraphicalFrame::CloseChannel { channel_id: 1 })
            );
            task.await.unwrap();
            assert!(matches!(
                event_rx.recv().await,
                Some(GraphicalEvent::ChannelFinished(1))
            ));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn graphical_channel_close_interrupts_full_control_queue() {
        time::timeout(Duration::from_secs(2), async {
            let (stream, mut daemon) = UnixStream::pair().unwrap();
            let (reader, writer) = stream.into_split();
            let (_commands, command_rx) = mpsc::channel(CHANNEL_QUEUE_FRAMES);
            let (control, _control_rx) = mpsc::channel(1);
            control.send(GraphicalFrame::HelloAck).await.unwrap();
            let (events, mut event_rx) = mpsc::channel(1);
            let (data, _data_rx) = fair_data_queue();
            let cancellation = CancellationToken::new();
            let task = tokio::spawn(run_graphical_channel(
                1,
                reader,
                writer,
                command_rx,
                ChannelOutput {
                    control,
                    data: data.channel(1),
                    events,
                },
                cancellation.clone(),
            ));
            daemon.shutdown().await.unwrap();
            assert_eq!(daemon.read(&mut [0; 1]).await.unwrap(), 0);
            cancellation.cancel();
            task.await.unwrap();
            assert!(matches!(
                event_rx.recv().await,
                Some(GraphicalEvent::ChannelFinished(1))
            ));
        })
        .await
        .unwrap();
    }

    async fn saturated_graphical_writer_teardown(cancel: bool) {
        time::timeout(Duration::from_secs(2), async {
            let (stream, mut daemon) = UnixStream::pair().unwrap();
            // Saturate the kernel send buffer before starting the pump.
            stream.writable().await.unwrap();
            let mut buffered = 0;
            loop {
                match stream.try_write(&[0x55; MAX_DATA_BYTES]) {
                    Ok(count) => buffered += count,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => panic!("{error}"),
                }
            }
            assert!(buffered > 0);
            let (reader, writer) = stream.into_split();
            let (commands, command_rx) = mpsc::channel(CHANNEL_QUEUE_FRAMES);
            commands
                .send(ChannelCommand::Data(vec![0xaa; MAX_DATA_BYTES]))
                .await
                .unwrap();
            let (control, mut control_rx) = mpsc::channel(4);
            let (events, mut event_rx) = mpsc::channel(4);
            let (data, _data_rx) = fair_data_queue();
            let cancellation = CancellationToken::new();
            let task = tokio::spawn(run_graphical_channel(
                1,
                reader,
                writer,
                command_rx,
                ChannelOutput {
                    control,
                    data: data.channel(1),
                    events,
                },
                cancellation.clone(),
            ));
            while commands.capacity() != CHANNEL_QUEUE_FRAMES {
                tokio::task::yield_now().await;
            }
            if cancel {
                cancellation.cancel();
            } else {
                daemon.shutdown().await.unwrap();
            }
            task.await.unwrap();
            assert!(matches!(
                event_rx.recv().await,
                Some(GraphicalEvent::ChannelFinished(1))
            ));
            if !cancel {
                assert_eq!(
                    control_rx.recv().await,
                    Some(GraphicalFrame::CloseChannel { channel_id: 1 })
                );
            }
            let mut received = Vec::new();
            daemon.read_to_end(&mut received).await.unwrap();
            assert_eq!(received.len(), buffered);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn graphical_channel_cancels_saturated_daemon_writer() {
        saturated_graphical_writer_teardown(true).await;
    }

    #[tokio::test]
    async fn graphical_channel_daemon_eof_ends_saturated_writer() {
        saturated_graphical_writer_teardown(false).await;
    }

    #[tokio::test]
    async fn graphical_channel_close_interrupts_blocked_output_drain() {
        time::timeout(Duration::from_secs(2), async {
            let (stream, mut daemon) = UnixStream::pair().unwrap();
            let (reader, writer) = stream.into_split();
            let (_commands, command_rx) = mpsc::channel(CHANNEL_QUEUE_FRAMES);
            let (control, _control_rx) = mpsc::channel(1);
            let (events, mut event_rx) = mpsc::channel(1);
            let (data, mut data_rx) = fair_data_queue();
            let cancellation = CancellationToken::new();
            let task = tokio::spawn(run_graphical_channel(
                1,
                reader,
                writer,
                command_rx,
                ChannelOutput {
                    control,
                    data: data.channel(1),
                    events,
                },
                cancellation.clone(),
            ));
            daemon.write_all(b"pending output").await.unwrap();
            let in_flight = data_rx.recv().await.unwrap();
            daemon.shutdown().await.unwrap();
            // Socket lifetime must not depend on the physical output writer draining.
            assert_eq!(daemon.read(&mut [0; 1]).await.unwrap(), 0);
            cancellation.cancel();
            task.await.unwrap();
            assert!(matches!(
                event_rx.recv().await,
                Some(GraphicalEvent::ChannelFinished(1))
            ));
            drop(in_flight);
        })
        .await
        .unwrap();
    }

    fn validated_pair() -> (ValidatedConnection, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        let peer_pidfd =
            nix::sys::socket::getsockopt(&stream, nix::sys::socket::sockopt::PeerPidfd).unwrap();
        (ValidatedConnection { stream, peer_pidfd }, peer)
    }

    fn queued_connector(
        connections: Arc<Mutex<VecDeque<ValidatedConnection>>>,
    ) -> impl Fn() -> std::future::Ready<Result<ValidatedConnection>> {
        move || {
            std::future::ready(
                connections
                    .lock()
                    .unwrap()
                    .pop_front()
                    .context("test connector exhausted"),
            )
        }
    }

    fn test_directory(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = env::temp_dir().join(format!("r-{label:.12}-{}-{nonce:x}", std::process::id()));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    #[tokio::test]
    async fn validated_connect_requires_owner_only_stable_socket() {
        let directory = test_directory("socket");
        let path = directory.join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await.unwrap().0 });

        let expected_peer = env::current_exe().unwrap();
        let connection =
            connect_validated_for(&path, &expected_peer, &VerifiedDaemonCopy::default())
                .await
                .unwrap();
        assert!(
            rustix::io::fcntl_getfd(&connection.stream)
                .unwrap()
                .contains(rustix::io::FdFlags::CLOEXEC)
        );
        let peer = accepted.await.unwrap();
        drop(connection);
        drop(peer);
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            connect_validated_for(&path, &expected_peer, &VerifiedDaemonCopy::default())
                .await
                .is_err()
        );

        fs::remove_file(path).unwrap();
        fs::remove_dir(directory).unwrap();
    }

    #[tokio::test]
    async fn same_uid_non_daemon_peer_is_rejected() {
        let directory = test_directory("peer");
        let path = directory.join("daemon.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let accepted = tokio::spawn(async move { listener.accept().await.unwrap().0 });

        let error =
            connect_validated_for(&path, Path::new("/bin/sh"), &VerifiedDaemonCopy::default())
                .await
                .unwrap_err();
        assert!(error.to_string().contains("adjacent splinterd"));
        drop(accepted.await.unwrap());
        fs::remove_file(path).unwrap();
        fs::remove_dir(directory).unwrap();
    }

    /// A memfd holding `bytes`, sealed with exactly `seals`.
    fn memfd_copy(bytes: &[u8], seals: SealFlags) -> File {
        use std::io::Write as _;
        let descriptor = rustix::fs::memfd_create(
            "splinterm-relay-test-daemon",
            rustix::fs::MemfdFlags::CLOEXEC | rustix::fs::MemfdFlags::ALLOW_SEALING,
        )
        .unwrap();
        let mut file = File::from(descriptor);
        file.write_all(bytes).unwrap();
        if !seals.is_empty() {
            rustix::fs::fcntl_add_seals(&file, seals).unwrap();
        }
        file
    }

    /// Opens `file` again by path, as the relay opens `/proc/<pid>/exe`.
    fn reopened(file: &File) -> File {
        use std::os::fd::AsRawFd as _;
        File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap()
    }

    fn installed_daemon(label: &str, bytes: &[u8]) -> (PathBuf, File) {
        let directory = test_directory(label);
        let path = directory.join("splinterd");
        fs::write(&path, bytes).unwrap();
        let file = File::open(&path).unwrap();
        (directory, file)
    }

    fn daemon_bytes() -> Vec<u8> {
        // Spans several compare chunks and ends mid-chunk.
        (0..(COMPARE_CHUNK_BYTES * 3 + 517))
            .map(|index| u8::try_from(index % 251).unwrap())
            .collect()
    }

    #[test]
    fn a_sealed_copy_of_the_adjacent_daemon_is_the_daemon() {
        let bytes = daemon_bytes();
        let (directory, expected) = installed_daemon("sealed", &bytes);
        let copy = memfd_copy(&bytes, IMMUTABLE_SEALS);
        let verified = VerifiedDaemonCopy::default();
        assert!(runs_adjacent_daemon(reopened(&copy), reopened(&expected), &verified).unwrap());
        {
            let entry = verified.entry.lock().unwrap();
            let entry = entry.as_ref().unwrap();
            // Both compared files stay open, so neither inode can be reused.
            assert_eq!(
                file_identity(&entry.held_copy.metadata().unwrap()),
                file_identity(&copy.metadata().unwrap())
            );
            assert_eq!(
                file_identity(&entry.held_expected.metadata().unwrap()),
                file_identity(&expected.metadata().unwrap())
            );
        }
        // Remembered: accepted again without comparing, while held open.
        assert!(runs_adjacent_daemon(reopened(&copy), reopened(&expected), &verified).unwrap());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn the_adjacent_file_itself_is_the_daemon() {
        let (directory, expected) = installed_daemon("same", &daemon_bytes());
        let verified = VerifiedDaemonCopy::default();
        let peer = File::open(directory.join("splinterd")).unwrap();
        assert!(runs_adjacent_daemon(peer, expected, &verified).unwrap());
        assert!(verified.entry.lock().unwrap().is_none());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn an_unsealed_or_partly_sealed_copy_is_refused() {
        let bytes = daemon_bytes();
        let (directory, expected) = installed_daemon("unsealed", &bytes);
        for seals in [
            SealFlags::empty(),
            SealFlags::WRITE,
            SealFlags::WRITE | SealFlags::GROW | SealFlags::SHRINK,
            SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL,
        ] {
            let copy = memfd_copy(&bytes, seals);
            let verified = VerifiedDaemonCopy::default();
            assert!(
                !runs_adjacent_daemon(reopened(&copy), reopened(&expected), &verified).unwrap(),
                "{seals:?}"
            );
            assert!(verified.entry.lock().unwrap().is_none());
        }
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_sealed_copy_of_other_bytes_is_refused() {
        let bytes = daemon_bytes();
        let (directory, expected) = installed_daemon("other", &bytes);
        let verified = VerifiedDaemonCopy::default();
        let mut changed = bytes.clone();
        let last = changed.len() - 1;
        changed[last] ^= 1;
        let different = memfd_copy(&changed, IMMUTABLE_SEALS);
        assert!(
            !runs_adjacent_daemon(reopened(&different), reopened(&expected), &verified).unwrap()
        );
        let shorter = memfd_copy(&bytes[..last], IMMUTABLE_SEALS);
        assert!(!runs_adjacent_daemon(reopened(&shorter), reopened(&expected), &verified).unwrap());
        let mut longer = bytes.clone();
        longer.push(0);
        let longer = memfd_copy(&longer, IMMUTABLE_SEALS);
        assert!(!runs_adjacent_daemon(reopened(&longer), reopened(&expected), &verified).unwrap());
        assert!(verified.entry.lock().unwrap().is_none());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn an_unsealed_regular_file_copy_is_refused() {
        let bytes = daemon_bytes();
        let (directory, expected) = installed_daemon("regular", &bytes);
        let copy_path = directory.join("splinterd-copy");
        fs::write(&copy_path, &bytes).unwrap();
        let verified = VerifiedDaemonCopy::default();
        assert!(
            !runs_adjacent_daemon(File::open(&copy_path).unwrap(), expected, &verified).unwrap()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn a_replaced_adjacent_daemon_is_compared_again() {
        let bytes = daemon_bytes();
        let (directory, expected) = installed_daemon("replaced", &bytes);
        let copy = memfd_copy(&bytes, IMMUTABLE_SEALS);
        let verified = VerifiedDaemonCopy::default();
        assert!(runs_adjacent_daemon(reopened(&copy), expected, &verified).unwrap());
        // A package upgrade installs a different splinterd at a new inode.
        let mut upgraded = bytes.clone();
        upgraded[0] ^= 1;
        let replacement = directory.join("splinterd.new");
        fs::write(&replacement, &upgraded).unwrap();
        fs::rename(&replacement, directory.join("splinterd")).unwrap();
        let upgraded_file = File::open(directory.join("splinterd")).unwrap();
        assert!(!runs_adjacent_daemon(reopened(&copy), upgraded_file, &verified).unwrap());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn an_adjacent_daemon_rewritten_in_place_is_compared_again() {
        use std::io::Write as _;
        let bytes = daemon_bytes();
        let (directory, expected) = installed_daemon("rewritten", &bytes);
        let copy = memfd_copy(&bytes, IMMUTABLE_SEALS);
        let verified = VerifiedDaemonCopy::default();
        assert!(runs_adjacent_daemon(reopened(&copy), reopened(&expected), &verified).unwrap());
        // The same inode is rewritten with other bytes of the same length.
        let before = expected.metadata().unwrap();
        let mut rewritten = bytes.clone();
        rewritten[0] ^= 1;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .open(directory.join("splinterd"))
            .unwrap();
        // Coarse timestamp clocks can leave the change time equal briefly.
        let mut after = before.clone();
        for _ in 0..200 {
            writer.write_all_at(&rewritten, 0).unwrap();
            after = expected.metadata().unwrap();
            if (after.ctime(), after.ctime_nsec()) != (before.ctime(), before.ctime_nsec()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(after.ino(), before.ino());
        assert_ne!(
            (after.ctime(), after.ctime_nsec()),
            (before.ctime(), before.ctime_nsec())
        );
        writer.flush().unwrap();
        assert!(!runs_adjacent_daemon(reopened(&copy), reopened(&expected), &verified).unwrap());
        fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn relay_is_byte_transparent_and_preserves_input_half_close() {
        let (mut input_writer, input_reader) = tokio::io::duplex(32 * 1024);
        let (output_writer, mut output_reader) = tokio::io::duplex(32 * 1024);
        let (relay_socket, mut daemon_socket) = UnixStream::pair().unwrap();
        let request = vec![0xa5; 2 * 1024 * 1024];
        let response = vec![0x5a; 2 * 1024 * 1024];
        let expected_request = request.clone();
        let expected_response = response.clone();

        let relay = tokio::spawn(relay_streams(input_reader, output_writer, relay_socket));
        let input = tokio::spawn(async move {
            input_writer.write_all(&request).await.unwrap();
            input_writer.shutdown().await.unwrap();
        });
        let daemon = tokio::spawn(async move {
            let mut received = Vec::new();
            daemon_socket.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, expected_request);
            daemon_socket.write_all(&response).await.unwrap();
            daemon_socket.shutdown().await.unwrap();
        });
        let output = tokio::spawn(async move {
            let mut received = Vec::new();
            output_reader.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, expected_response);
        });

        time::timeout(Duration::from_secs(10), async {
            input.await.unwrap();
            daemon.await.unwrap();
            relay.await.unwrap().unwrap();
            output.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn upstream_backpressure_is_bounded_until_daemon_reads() {
        let (mut input_writer, input_reader) = tokio::io::duplex(1024);
        let (output_writer, _output_reader) = tokio::io::duplex(1024);
        let (relay_socket, mut daemon_socket) = UnixStream::pair().unwrap();
        let relay = tokio::spawn(relay_streams(input_reader, output_writer, relay_socket));
        let input = tokio::spawn(async move {
            input_writer
                .write_all(&vec![0x3c; 1024 * 1024])
                .await
                .unwrap();
            input_writer.shutdown().await.unwrap();
        });

        time::sleep(Duration::from_millis(100)).await;
        assert!(!input.is_finished(), "upstream ignored daemon backpressure");
        let daemon = tokio::spawn(async move {
            let mut received = Vec::new();
            daemon_socket.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, vec![0x3c; 1024 * 1024]);
        });
        time::timeout(Duration::from_secs(10), async {
            input.await.unwrap();
            daemon.await.unwrap();
            relay.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn daemon_eof_cancels_a_blocked_input_direction() {
        let (_input_writer, input_reader) = tokio::io::duplex(1024);
        let (output_writer, mut output_reader) = tokio::io::duplex(1024);
        let (relay_socket, daemon_socket) = UnixStream::pair().unwrap();
        drop(daemon_socket);

        time::timeout(
            Duration::from_secs(2),
            relay_streams(input_reader, output_writer, relay_socket),
        )
        .await
        .unwrap()
        .unwrap();
        let mut output = Vec::new();
        output_reader.read_to_end(&mut output).await.unwrap();
        assert!(output.is_empty());
    }

    #[test]
    fn graphical_queue_cap_rejects_before_exceeding_byte_bound() {
        let (commands, _receiver) = mpsc::channel(CHANNEL_QUEUE_FRAMES);
        for _ in 0..CHANNEL_QUEUE_FRAMES {
            commands
                .try_send(ChannelCommand::Data(vec![0; MAX_DATA_BYTES]))
                .unwrap();
        }
        assert!(
            commands
                .try_send(ChannelCommand::Data(vec![0; MAX_DATA_BYTES]))
                .is_err()
        );
        assert_eq!(
            CHANNEL_QUEUE_FRAMES * MAX_DATA_BYTES,
            MAX_CHANNEL_QUEUED_BYTES
        );
    }

    #[tokio::test]
    async fn input_reader_cancellation_unblocks_a_full_frame_queue() {
        let (mut input_writer, input_reader) = tokio::io::duplex(64);
        let (input_tx, mut input_rx) = mpsc::channel(1);
        let cancellation = CancellationToken::new();
        let reader = tokio::spawn(run_graphical_input_reader(
            input_reader,
            VERSION_V1,
            input_tx,
            cancellation.clone(),
        ));

        write_graphical_frame(
            &mut input_writer,
            &GraphicalFrame::OpenChannel { channel_id: 1 },
        )
        .await
        .unwrap();
        time::timeout(Duration::from_secs(1), async {
            while input_rx.len() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        write_graphical_frame(
            &mut input_writer,
            &GraphicalFrame::OpenChannel { channel_id: 2 },
        )
        .await
        .unwrap();
        tokio::task::yield_now().await;
        cancellation.cancel();
        time::timeout(Duration::from_secs(1), reader)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            input_rx.recv().await.unwrap().unwrap(),
            Some(GraphicalFrame::OpenChannel { channel_id: 1 })
        );
    }

    #[tokio::test]
    async fn channel_event_does_not_cancel_fragmented_outer_frame_read() {
        let (connection, daemon) = validated_pair();
        let (later_connection, _later_daemon) = validated_pair();
        let connections = Arc::new(Mutex::new(VecDeque::from([connection, later_connection])));
        let (mut client_input, relay_input) = tokio::io::duplex(1);
        let (relay_output, mut client_output) = tokio::io::duplex(32 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connector(
            relay_input,
            relay_output,
            queued_connector(connections),
        ));

        write_graphical_frame(&mut client_input, &GraphicalFrame::Hello)
            .await
            .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::HelloAck)
        );
        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::OpenChannel { channel_id: 1 },
        )
        .await
        .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::ChannelOpened { channel_id: 1 })
        );

        let (mut encoded_writer, mut encoded_reader) = tokio::io::duplex(64);
        write_graphical_frame(
            &mut encoded_writer,
            &GraphicalFrame::OpenChannel { channel_id: 2 },
        )
        .await
        .unwrap();
        let mut encoded = [0_u8; 16];
        encoded_reader.read_exact(&mut encoded).await.unwrap();
        client_input.write_all(&encoded[..1]).await.unwrap();
        // Capacity one makes completion of the second write proof that the
        // reader consumed at least the first byte of this frame.
        client_input.write_all(&encoded[1..2]).await.unwrap();

        drop(daemon);
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::CloseChannel { channel_id: 1 })
        );
        client_input.write_all(&encoded[2..]).await.unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::ChannelOpened { channel_id: 2 })
        );

        client_input.shutdown().await.unwrap();
        time::timeout(Duration::from_secs(2), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn crossed_close_after_channel_local_eof_preserves_later_admission() {
        let (connection, mut daemon) = validated_pair();
        let (later_connection, _later_daemon) = validated_pair();
        let connections = Arc::new(Mutex::new(VecDeque::from([connection, later_connection])));
        let (mut client_input, relay_input) = tokio::io::duplex(32 * 1024);
        let (relay_output, mut client_output) = tokio::io::duplex(32 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connector(
            relay_input,
            relay_output,
            queued_connector(connections),
        ));

        write_graphical_frame(&mut client_input, &GraphicalFrame::Hello)
            .await
            .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::HelloAck)
        );
        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::OpenChannel { channel_id: 1 },
        )
        .await
        .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::ChannelOpened { channel_id: 1 })
        );
        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::Data {
                channel_id: 1,
                bytes: b"request".to_vec(),
            },
        )
        .await
        .unwrap();
        let daemon_task = tokio::spawn(async move {
            let mut request = [0_u8; 7];
            daemon.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"request");
            daemon.write_all(b"response").await.unwrap();
            daemon.shutdown().await.unwrap();
        });
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::Data {
                channel_id: 1,
                bytes: b"response".to_vec(),
            })
        );
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::CloseChannel { channel_id: 1 })
        );
        daemon_task.await.unwrap();

        // The local connection can finish concurrently with daemon EOF. Its
        // ordered half-close and close may therefore cross the relay's
        // channel-local close.
        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::HalfClose { channel_id: 1 },
        )
        .await
        .unwrap();
        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::CloseChannel { channel_id: 1 },
        )
        .await
        .unwrap();
        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::OpenChannel { channel_id: 2 },
        )
        .await
        .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::ChannelOpened { channel_id: 2 })
        );

        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::CloseChannel { channel_id: 3 },
        )
        .await
        .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::SessionError {
                reason: "close targeted an unknown logical channel".to_owned(),
            })
        );
        client_input.shutdown().await.unwrap();
        time::timeout(Duration::from_secs(2), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn graphical_channel_limit_rejects_before_another_socket_open() {
        let opened = Arc::new(AtomicUsize::new(0));
        let peers = Arc::new(Mutex::new(Vec::new()));
        let connector = {
            let opened = opened.clone();
            let peers = peers.clone();
            move || {
                let (connection, peer) = validated_pair();
                peers.lock().unwrap().push(peer);
                opened.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(connection))
            }
        };
        let (mut client_input, relay_input) = tokio::io::duplex(64 * 1024);
        let (relay_output, mut client_output) = tokio::io::duplex(64 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connector(
            relay_input,
            relay_output,
            connector,
        ));
        write_graphical_frame(&mut client_input, &GraphicalFrame::Hello)
            .await
            .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::HelloAck)
        );
        for channel_id in 1..=u32::try_from(MAX_LOGICAL_CHANNELS + 1).unwrap() {
            write_graphical_frame(
                &mut client_input,
                &GraphicalFrame::OpenChannel { channel_id },
            )
            .await
            .unwrap();
            let response = read_graphical_frame(&mut client_output).await.unwrap();
            if usize::try_from(channel_id).unwrap() <= MAX_LOGICAL_CHANNELS {
                assert_eq!(response, Some(GraphicalFrame::ChannelOpened { channel_id }));
            } else {
                assert!(matches!(
                    response,
                    Some(GraphicalFrame::ChannelRejected { channel_id: rejected, .. })
                        if rejected == channel_id
                ));
            }
        }
        assert_eq!(opened.load(Ordering::SeqCst), MAX_LOGICAL_CHANNELS);
        client_input.shutdown().await.unwrap();
        time::timeout(Duration::from_secs(2), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn corrupt_outer_framing_closes_every_active_channel() {
        let (connection, mut daemon) = validated_pair();
        let connections = Arc::new(Mutex::new(VecDeque::from([connection])));
        let (mut client_input, relay_input) = tokio::io::duplex(32 * 1024);
        let (relay_output, mut client_output) = tokio::io::duplex(32 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connector(
            relay_input,
            relay_output,
            queued_connector(connections),
        ));
        write_graphical_frame(&mut client_input, &GraphicalFrame::Hello)
            .await
            .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::HelloAck)
        );
        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::OpenChannel { channel_id: 1 },
        )
        .await
        .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::ChannelOpened { channel_id: 1 })
        );
        client_input.write_all(&[0_u8; 16]).await.unwrap();
        assert!(matches!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::SessionError { reason }) if reason.contains("magic")
        ));
        time::timeout(Duration::from_secs(2), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut byte = [0_u8; 1];
        assert_eq!(daemon.read(&mut byte).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn validated_daemon_death_fails_the_graphical_session() {
        let mut child = std::process::Command::new("sleep")
            .arg("0.1")
            .spawn()
            .unwrap();
        let pid = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
        let peer_pidfd =
            rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap();
        let (stream, _daemon) = UnixStream::pair().unwrap();
        let connection = ValidatedConnection { stream, peer_pidfd };
        let connections = Arc::new(Mutex::new(VecDeque::from([connection])));
        let (mut client_input, relay_input) = tokio::io::duplex(32 * 1024);
        let (relay_output, mut client_output) = tokio::io::duplex(32 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connector(
            relay_input,
            relay_output,
            queued_connector(connections),
        ));
        write_graphical_frame(&mut client_input, &GraphicalFrame::Hello)
            .await
            .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::HelloAck)
        );
        write_graphical_frame(
            &mut client_input,
            &GraphicalFrame::OpenChannel { channel_id: 1 },
        )
        .await
        .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::ChannelOpened { channel_id: 1 })
        );
        assert!(matches!(
            time::timeout(Duration::from_secs(2), read_graphical_frame(&mut client_output))
                .await
                .unwrap()
                .unwrap(),
            Some(GraphicalFrame::SessionError { reason }) if reason.contains("splinterd process exited")
        ));
        time::timeout(Duration::from_secs(2), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn output_heavy_channel_does_not_starve_small_channel() {
        let (first, mut first_daemon) = validated_pair();
        let (second, mut second_daemon) = validated_pair();
        let connections = Arc::new(Mutex::new(VecDeque::from([first, second])));
        let (mut client_input, relay_input) = tokio::io::duplex(64 * 1024);
        let (relay_output, mut client_output) = tokio::io::duplex(64 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connector(
            relay_input,
            relay_output,
            queued_connector(connections),
        ));
        write_graphical_frame(&mut client_input, &GraphicalFrame::Hello)
            .await
            .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::HelloAck)
        );
        for channel_id in [1, 2] {
            write_graphical_frame(
                &mut client_input,
                &GraphicalFrame::OpenChannel { channel_id },
            )
            .await
            .unwrap();
            assert_eq!(
                read_graphical_frame(&mut client_output).await.unwrap(),
                Some(GraphicalFrame::ChannelOpened { channel_id })
            );
        }
        let heavy = tokio::spawn(async move {
            for _ in 0..(CHANNEL_QUEUE_FRAMES * 2) {
                if first_daemon
                    .write_all(&vec![0x55; MAX_DATA_BYTES])
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        second_daemon.write_all(b"small").await.unwrap();
        let mut preceding = 0_usize;
        loop {
            match read_graphical_frame(&mut client_output).await.unwrap() {
                Some(GraphicalFrame::Data {
                    channel_id: 2,
                    bytes,
                }) => {
                    assert_eq!(bytes, b"small");
                    break;
                }
                Some(GraphicalFrame::Data { channel_id: 1, .. }) => preceding += 1,
                other => panic!("unexpected fairness frame: {other:?}"),
            }
            assert!(
                preceding <= CHANNEL_QUEUE_FRAMES + 1,
                "small channel was starved beyond the aggregate queue bound"
            );
        }
        client_input.shutdown().await.unwrap();
        time::timeout(Duration::from_secs(2), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut closed = [0_u8; 1];
        assert_eq!(
            time::timeout(Duration::from_secs(1), second_daemon.read(&mut closed))
                .await
                .unwrap()
                .unwrap(),
            0,
            "session EOF did not close every active daemon channel"
        );
        let _ = heavy.await;
    }

    #[test]
    fn image_socket_path_appends_content_suffix() {
        assert_eq!(
            image_socket_path(Path::new("/run/user/1000/splinterm/splinterd.sock")),
            PathBuf::from("/run/user/1000/splinterm/splinterd.sock.content")
        );
    }

    #[tokio::test]
    async fn graphical_relay_negotiates_v1_and_v2_and_rejects_incompatible_versions() {
        // 1. Legacy v1 client negotiates v1 with a v1..=v2 relay and cannot open image channels.
        let (control, _control_peer) = validated_pair();
        let control_queue = Arc::new(Mutex::new(VecDeque::from([control])));
        let (mut client_input, relay_input) = tokio::io::duplex(32 * 1024);
        let (relay_output, mut client_output) = tokio::io::duplex(32 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connectors(
            relay_input,
            relay_output,
            MIN_VERSION,
            MAX_VERSION,
            queued_connector(control_queue),
            || std::future::ready(Err(anyhow::anyhow!("image connector should not run on v1"))),
        ));
        write_client_hello(&mut client_input, VERSION_V1, VERSION_V1)
            .await
            .unwrap();
        assert_eq!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::HelloAck)
        );
        // Sending raw SPGR v1 header stamped with OpenImageChannel (kind 10) fails closed.
        let mut bad_v1 = [0_u8; 16];
        bad_v1[..4].copy_from_slice(b"SPGR");
        bad_v1[4..6].copy_from_slice(&VERSION_V1.to_be_bytes());
        bad_v1[6] = 10;
        bad_v1[8..12].copy_from_slice(&1_u32.to_be_bytes());
        client_input.write_all(&bad_v1).await.unwrap();
        assert!(matches!(
            read_graphical_frame(&mut client_output).await.unwrap(),
            Some(GraphicalFrame::SessionError { reason }) if reason.contains("frame kind is invalid")
        ));
        time::timeout(Duration::from_secs(2), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        // 2. Disjoint future version range receives SessionError and relay exits with error.
        let (mut client_input, relay_input) = tokio::io::duplex(32 * 1024);
        let (relay_output, mut client_output) = tokio::io::duplex(32 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connectors(
            relay_input,
            relay_output,
            MIN_VERSION,
            MAX_VERSION,
            || std::future::ready(Err(anyhow::anyhow!("unused"))),
            || std::future::ready(Err(anyhow::anyhow!("unused"))),
        ));
        let mut future_hello = Vec::with_capacity(20);
        future_hello.extend_from_slice(b"SPGR");
        future_hello.extend_from_slice(&3_u16.to_be_bytes());
        future_hello.push(1);
        future_hello.push(0);
        future_hello.extend_from_slice(&0_u32.to_be_bytes());
        future_hello.extend_from_slice(&4_u32.to_be_bytes());
        future_hello.extend_from_slice(&3_u16.to_be_bytes());
        future_hello.extend_from_slice(&3_u16.to_be_bytes());
        client_input.write_all(&future_hello).await.unwrap();
        assert!(matches!(
            read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                .await
                .unwrap(),
            Some(GraphicalFrame::SessionError { reason }) if reason.contains("version is incompatible")
        ));
        assert!(
            time::timeout(Duration::from_secs(2), relay)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );

        // 3. v2 client downgrades cleanly to v1 when server only supports v1..=v1.
        let (client_to_relay, relay_input) = tokio::io::duplex(32 * 1024);
        let (relay_output, relay_to_client) = tokio::io::duplex(32 * 1024);
        let relay = tokio::spawn(run_graphical_streams_with_connectors(
            relay_input,
            relay_output,
            VERSION_V1,
            VERSION_V1,
            || std::future::ready(Ok(validated_pair().0)),
            || std::future::ready(Err(anyhow::anyhow!("unused"))),
        ));
        let client = ClientMultiplexer::negotiate_range(
            relay_to_client,
            client_to_relay,
            MIN_VERSION,
            MAX_VERSION,
        )
        .await
        .unwrap();
        assert_eq!(client.protocol_version(), VERSION_V1);
        assert!(!client.supports_image_channels());
        drop(client);
        time::timeout(Duration::from_secs(2), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "end-to-end test covers open, cap rejection, close drain, and reopen in sequence"
    )]
    async fn graphical_relay_routes_image_channels_and_enforces_concurrency_cap_before_connect() {
        time::timeout(Duration::from_secs(4), async {
            let control_opens = Arc::new(AtomicUsize::new(0));
            let image_opens = Arc::new(AtomicUsize::new(0));
            let image_peers = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
            let control_peers = Arc::new(Mutex::new(Vec::<UnixStream>::new()));

            let control_connector = {
                let control_opens = control_opens.clone();
                let control_peers = control_peers.clone();
                move || {
                    let (connection, peer) = validated_pair();
                    control_peers.lock().unwrap().push(peer);
                    control_opens.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Ok(connection))
                }
            };
            let image_connector = {
                let image_opens = image_opens.clone();
                let image_peers = image_peers.clone();
                move || {
                    let (connection, peer) = validated_pair();
                    image_peers.lock().unwrap().push(peer);
                    image_opens.fetch_add(1, Ordering::SeqCst);
                    std::future::ready(Ok(connection))
                }
            };

            let (mut client_input, relay_input) = tokio::io::duplex(64 * 1024);
            let (relay_output, mut client_output) = tokio::io::duplex(64 * 1024);
            let relay = tokio::spawn(run_graphical_streams_with_connectors(
                relay_input,
                relay_output,
                MIN_VERSION,
                MAX_VERSION,
                control_connector,
                image_connector,
            ));

            write_client_hello(&mut client_input, MIN_VERSION, MAX_VERSION)
                .await
                .unwrap();
            assert_eq!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::HelloAck)
            );

            // Open one control channel (id 1) and MAX_IMAGE_TRANSFERS_PER_DAEMON image channels (ids 2..=5).
            write_graphical_frame_versioned(
                &mut client_input,
                VERSION_V2,
                &GraphicalFrame::OpenChannel { channel_id: 1 },
            )
            .await
            .unwrap();
            assert_eq!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::ChannelOpened { channel_id: 1 })
            );
            assert_eq!(control_opens.load(Ordering::SeqCst), 1);

            for offset in 0..u32::try_from(MAX_IMAGE_TRANSFERS_PER_DAEMON).unwrap() {
                let channel_id = 2 + offset;
                write_graphical_frame_versioned(
                    &mut client_input,
                    VERSION_V2,
                    &GraphicalFrame::OpenImageChannel { channel_id },
                )
                .await
                .unwrap();
                assert_eq!(
                    read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                        .await
                        .unwrap(),
                    Some(GraphicalFrame::ChannelOpened { channel_id })
                );
            }
            assert_eq!(
                image_opens.load(Ordering::SeqCst),
                MAX_IMAGE_TRANSFERS_PER_DAEMON
            );

            // 5th concurrent image channel MUST be rejected BEFORE calling image_connector.
            let rejected_id = u32::try_from(MAX_IMAGE_TRANSFERS_PER_DAEMON + 2).unwrap();
            write_graphical_frame_versioned(
                &mut client_input,
                VERSION_V2,
                &GraphicalFrame::OpenImageChannel {
                    channel_id: rejected_id,
                },
            )
            .await
            .unwrap();
            assert!(matches!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::ChannelRejected { channel_id, reason })
                    if channel_id == rejected_id && reason.contains("image channel limit")
            ));
            assert_eq!(
                image_opens.load(Ordering::SeqCst),
                MAX_IMAGE_TRANSFERS_PER_DAEMON
            );

            // Close one image peer so the relay finishes that channel and frees its slot.
            let mut finished_peer = image_peers.lock().unwrap().pop().unwrap();
            finished_peer.write_all(b"SPIM-binary").await.unwrap();
            finished_peer.shutdown().await.unwrap();
            drop(finished_peer);
            assert_eq!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::Data {
                    channel_id: u32::try_from(MAX_IMAGE_TRANSFERS_PER_DAEMON + 1).unwrap(),
                    bytes: b"SPIM-binary".to_vec(),
                })
            );
            assert_eq!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::CloseChannel {
                    channel_id: u32::try_from(MAX_IMAGE_TRANSFERS_PER_DAEMON + 1).unwrap(),
                })
            );

            // A replacement image channel now opens cleanly.
            let next_id = rejected_id + 1;
            write_graphical_frame_versioned(
                &mut client_input,
                VERSION_V2,
                &GraphicalFrame::OpenImageChannel {
                    channel_id: next_id,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::ChannelOpened {
                    channel_id: next_id,
                })
            );
            assert_eq!(
                image_opens.load(Ordering::SeqCst),
                MAX_IMAGE_TRANSFERS_PER_DAEMON + 1
            );

            client_input.shutdown().await.unwrap();
            relay.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn image_channel_repeats_socket_mode_and_adjacent_daemon_validation_per_open() {
        time::timeout(Duration::from_secs(4), async {
            let directory = test_directory("img-valid");
            let control_path = directory.join("splinterd.sock");
            let image_path = image_socket_path(&control_path);
            let image_listener = UnixListener::bind(&image_path).unwrap();
            fs::set_permissions(&image_path, fs::Permissions::from_mode(0o600)).unwrap();

            let expected_peer = Arc::new(Mutex::new(env::current_exe().unwrap()));
            let verified = Arc::new(VerifiedDaemonCopy::default());

            let accept_task = tokio::spawn(async move {
                let (mut stream, _) = image_listener.accept().await.unwrap();
                let mut token = [0_u8; 8];
                stream.read_exact(&mut token).await.unwrap();
                assert_eq!(&token, b"tok-1234");
                stream.write_all(b"SPIM-ok").await.unwrap();
                stream.shutdown().await.unwrap();
                // Keep listener alive for subsequent rejected opens.
                image_listener
            });

            let (client_to_relay, relay_input) = tokio::io::duplex(64 * 1024);
            let (relay_output, relay_to_client) = tokio::io::duplex(64 * 1024);
            let image_path_clone = image_path.clone();
            let expected_peer_clone = expected_peer.clone();
            let verified_clone = verified.clone();
            let relay = tokio::spawn(run_graphical_streams_with_connectors(
                relay_input,
                relay_output,
                MIN_VERSION,
                MAX_VERSION,
                || std::future::ready(Err(anyhow::anyhow!("control unused"))),
                move || {
                    let path = image_path_clone.clone();
                    let expected = expected_peer_clone.lock().unwrap().clone();
                    let verified = verified_clone.clone();
                    async move { connect_validated_for(&path, &expected, &verified).await }
                },
            ));

            let client = ClientMultiplexer::negotiate_range(
                relay_to_client,
                client_to_relay,
                MIN_VERSION,
                MAX_VERSION,
            )
            .await
            .unwrap();
            assert_eq!(client.protocol_version(), VERSION_V2);

            // First image channel succeeds against the owner-only .content socket.
            let mut image = client.open_image_channel().await.unwrap();
            image.write_all(b"tok-1234").await.unwrap();
            let mut reply = Vec::new();
            image.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, b"SPIM-ok");
            drop(image);
            let listener = accept_task.await.unwrap();

            // Weakening the .content socket mode fails the next OpenImageChannel closed.
            fs::set_permissions(&image_path, fs::Permissions::from_mode(0o660)).unwrap();
            let err = client.open_image_channel().await.unwrap_err();
            assert!(err.to_string().contains("owner-only Unix socket"));
            fs::set_permissions(&image_path, fs::Permissions::from_mode(0o600)).unwrap();

            // Pointing expected_peer at a different executable fails the next OpenImageChannel.
            let accept_second = tokio::spawn(async move {
                let _ = listener.accept().await;
            });
            *expected_peer.lock().unwrap() = PathBuf::from("/bin/sh");
            let err = client.open_image_channel().await.unwrap_err();
            assert!(err.to_string().contains("adjacent splinterd"));
            accept_second.await.unwrap();

            assert_eq!(client.terminal_failure(), None);
            drop(client);
            relay.await.unwrap().unwrap();
            fs::remove_dir_all(directory).unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn daemon_death_on_active_image_channel_fails_session_closed() {
        time::timeout(Duration::from_secs(4), async {
            let mut child = std::process::Command::new("sleep")
                .arg("0.1")
                .spawn()
                .unwrap();
            let pid = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
            let peer_pidfd =
                rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).unwrap();
            let (stream, _daemon) = UnixStream::pair().unwrap();
            let image_connections = Arc::new(Mutex::new(VecDeque::from([ValidatedConnection {
                stream,
                peer_pidfd,
            }])));
            let (client_to_relay, relay_input) = tokio::io::duplex(32 * 1024);
            let (relay_output, relay_to_client) = tokio::io::duplex(32 * 1024);
            let relay = tokio::spawn(run_graphical_streams_with_connectors(
                relay_input,
                relay_output,
                MIN_VERSION,
                MAX_VERSION,
                || std::future::ready(Err(anyhow::anyhow!("control unused"))),
                queued_connector(image_connections),
            ));
            let client = ClientMultiplexer::negotiate_range(
                relay_to_client,
                client_to_relay,
                MIN_VERSION,
                MAX_VERSION,
            )
            .await
            .unwrap();
            let mut image = client.open_image_channel().await.unwrap();
            let reason = client.wait_closed().await;
            assert!(reason.contains("splinterd process exited"));
            let mut buf = Vec::new();
            image.read_to_end(&mut buf).await.unwrap();
            assert!(buf.is_empty());
            drop(image);
            drop(client);
            relay.await.unwrap().unwrap();
            child.wait().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn v2_keepalive_and_small_logical_channel_are_not_starved_by_saturated_image_channels() {
        time::timeout(Duration::from_secs(4), async {
            let (ctrl_conn, mut ctrl_daemon) = validated_pair();
            let mut img_conns = VecDeque::new();
            let mut img_daemons = Vec::new();
            for _ in 0..MAX_IMAGE_TRANSFERS_PER_DAEMON {
                let (conn, daemon) = validated_pair();
                img_conns.push_back(conn);
                img_daemons.push(daemon);
            }
            let ctrl_queue = Arc::new(Mutex::new(VecDeque::from([ctrl_conn])));
            let img_queue = Arc::new(Mutex::new(img_conns));
            let (client_to_relay, relay_input) = tokio::io::duplex(64 * 1024);
            let (relay_output, relay_to_client) = tokio::io::duplex(64 * 1024);
            let relay = tokio::spawn(run_graphical_streams_with_connectors(
                relay_input,
                relay_output,
                MIN_VERSION,
                MAX_VERSION,
                queued_connector(ctrl_queue),
                queued_connector(img_queue),
            ));
            let client = ClientMultiplexer::negotiate_range(
                relay_to_client,
                client_to_relay,
                MIN_VERSION,
                MAX_VERSION,
            )
            .await
            .unwrap();
            let mut ctrl = client.open_channel().await.unwrap();
            let mut images = Vec::new();
            for _ in 0..MAX_IMAGE_TRANSFERS_PER_DAEMON {
                images.push(client.open_image_channel().await.unwrap());
            }

            // Flood all 4 image channels concurrently.
            let flooders: Vec<_> = img_daemons
                .into_iter()
                .map(|mut daemon| {
                    tokio::spawn(async move {
                        for _ in 0..(CHANNEL_QUEUE_FRAMES * 2) {
                            if daemon.write_all(&vec![0x77; MAX_DATA_BYTES]).await.is_err() {
                                break;
                            }
                        }
                    })
                })
                .collect();

            // Keepalive ping MUST succeed promptly over the prioritized control queue.
            let rtt = client.keepalive(Duration::from_secs(1)).await.unwrap();
            assert!(rtt < Duration::from_secs(1));

            // Small logical channel MUST still receive bytes without being starved.
            ctrl_daemon.write_all(b"interactive").await.unwrap();
            let mut buf = [0_u8; 11];
            ctrl.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"interactive");
            assert_eq!(client.terminal_failure(), None);

            drop(images);
            drop(ctrl);
            drop(client);
            relay.await.unwrap().unwrap();
            for task in flooders {
                let _ = task.await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unsolicited_keepalive_pong_from_client_fails_relay_session_closed() {
        time::timeout(Duration::from_secs(2), async {
            let (connection, mut daemon) = validated_pair();
            let connections = Arc::new(Mutex::new(VecDeque::from([connection])));
            let (mut client_input, relay_input) = tokio::io::duplex(32 * 1024);
            let (relay_output, mut client_output) = tokio::io::duplex(32 * 1024);
            let relay = tokio::spawn(run_graphical_streams_with_connectors(
                relay_input,
                relay_output,
                MIN_VERSION,
                MAX_VERSION,
                queued_connector(connections),
                || std::future::ready(Err(anyhow::anyhow!("unused"))),
            ));
            write_client_hello(&mut client_input, MIN_VERSION, MAX_VERSION)
                .await
                .unwrap();
            assert_eq!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::HelloAck)
            );
            write_graphical_frame_versioned(
                &mut client_input,
                VERSION_V2,
                &GraphicalFrame::OpenChannel { channel_id: 1 },
            )
            .await
            .unwrap();
            assert_eq!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::ChannelOpened { channel_id: 1 })
            );
            write_graphical_frame_versioned(
                &mut client_input,
                VERSION_V2,
                &GraphicalFrame::KeepalivePong { nonce: 42 },
            )
            .await
            .unwrap();
            assert!(matches!(
                read_graphical_frame_versioned(&mut client_output, VERSION_V2)
                    .await
                    .unwrap(),
                Some(GraphicalFrame::SessionError { reason }) if reason.contains("invalid graphical relay frame")
            ));
            relay.await.unwrap().unwrap();
            let mut byte = [0_u8; 1];
            assert_eq!(daemon.read(&mut byte).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }
}
