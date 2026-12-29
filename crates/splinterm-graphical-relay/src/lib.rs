#![forbid(unsafe_code)]

//! Bounded binary framing for the SSH graphical-relay transport.
//!
//! This is an outer byte-channel protocol. It never parses or rewrites the
//! private daemon protocol carried in [`Frame::Data`].

use std::io::ErrorKind;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

mod client;
mod fair_queue;

pub use client::{ClientMultiplexer, LogicalChannel};
pub use fair_queue::{
    FairData, FairDataChannel, FairDataPermit, FairDataReceiver, FairDataSender, fair_data_queue,
};

/// Graphical relay protocol version 1 (original baseline).
pub const VERSION_V1: u16 = 1;
/// Graphical relay protocol version 2 (adds bounded `OpenImageChannel` and keepalive).
pub const VERSION_V2: u16 = 2;
/// Minimum supported graphical relay protocol version.
pub const MIN_VERSION: u16 = VERSION_V1;
/// Maximum supported graphical relay protocol version.
pub const MAX_VERSION: u16 = VERSION_V2;
/// Baseline graphical relay protocol version (v1).
pub const VERSION: u16 = VERSION_V1;
/// Maximum opaque bytes carried by one data frame.
pub const MAX_DATA_BYTES: usize = 16 * 1024;
/// Maximum diagnostic bytes carried by a rejection or session error.
pub const MAX_DIAGNOSTIC_BYTES: usize = 1024;
/// Exact payload length of a v2+ version-range `Hello` frame (`min_version`, `max_version`).
pub const HELLO_RANGE_PAYLOAD_BYTES: usize = 4;
/// Exact payload length of a v2+ keepalive ping or pong frame (`nonce: u64`).
pub const KEEPALIVE_PAYLOAD_BYTES: usize = 8;
/// Maximum Splints retained by one daemon topology and therefore one Window.
pub const MAX_NATIVE_WINDOW_SPLINTS: usize = 256;
/// Observation plus controller channels retained for each mapped Splint.
pub const RETAINED_CHANNELS_PER_SPLINT: usize = 2;
/// Topology, focus/identity, and bounded transient Window service allowance,
/// plus the [`CONSENT_RESPONDER_CHANNELS`] a remote Window's agent access
/// prompt responder holds for its lifetime (ADR 0015), so it never takes a
/// slot the other services count on.
pub const FIXED_WINDOW_SERVICE_CHANNELS: usize = 8 + CONSENT_RESPONDER_CHANNELS;
/// The long-lived channels a remote Window's consent responder holds: one.
pub const CONSENT_RESPONDER_CHANNELS: usize = 1;
/// Hard maximum channels for the largest supported native Window topology.
pub const MAX_LOGICAL_CHANNELS: usize =
    MAX_NATIVE_WINDOW_SPLINTS * RETAINED_CHANNELS_PER_SPLINT + FIXED_WINDOW_SERVICE_CHANNELS;
/// Hard maximum concurrent binary image-transfer channels per daemon (SPGR v2).
pub const MAX_IMAGE_TRANSFERS_PER_DAEMON: usize = 4;
/// Hard maximum total concurrent channels (logical plus image) per session.
pub const MAX_TOTAL_CHANNELS: usize = MAX_LOGICAL_CHANNELS + MAX_IMAGE_TRANSFERS_PER_DAEMON;
/// Maximum queued outgoing data per logical channel.
pub const MAX_CHANNEL_QUEUED_BYTES: usize = 64 * 1024;
/// Maximum queued outgoing data per image-transfer channel.
pub const MAX_IMAGE_CHANNEL_QUEUED_BYTES: usize = MAX_CHANNEL_QUEUED_BYTES;
/// Maximum queued incoming data per logical channel.
///
/// This matches the supported private-frame ceiling without parsing the opaque
/// payload, allowing one fragmented logical record to survive a delayed consumer.
pub const MAX_INCOMING_CHANNEL_QUEUED_BYTES: usize = 16 * 1024 * 1024;
/// Maximum queued incoming data per image-transfer channel.
///
/// Absorbs one full binary image chunk window (4 x 64 KiB plus headers) while
/// bounding per-image-channel memory well below the private-frame ceiling.
pub const MAX_INCOMING_IMAGE_CHANNEL_QUEUED_BYTES: usize = 512 * 1024;
/// Maximum aggregate queued incoming data across all concurrent image channels.
pub const MAX_IMAGE_SESSION_QUEUED_BYTES: usize =
    MAX_IMAGE_TRANSFERS_PER_DAEMON * MAX_INCOMING_IMAGE_CHANNEL_QUEUED_BYTES;
/// Maximum queued data across a complete graphical relay session.
pub const MAX_SESSION_QUEUED_BYTES: usize = MAX_LOGICAL_CHANNELS * MAX_CHANNEL_QUEUED_BYTES;

const MAGIC: [u8; 4] = *b"SPGR";
const HEADER_BYTES: usize = 16;
const KIND_HELLO: u8 = 1;
const KIND_HELLO_ACK: u8 = 2;
const KIND_OPEN_CHANNEL: u8 = 3;
const KIND_CHANNEL_OPENED: u8 = 4;
const KIND_CHANNEL_REJECTED: u8 = 5;
const KIND_DATA: u8 = 6;
const KIND_HALF_CLOSE: u8 = 7;
const KIND_CLOSE_CHANNEL: u8 = 8;
const KIND_SESSION_ERROR: u8 = 9;
const KIND_OPEN_IMAGE_CHANNEL: u8 = 10;
const KIND_KEEPALIVE_PING: u8 = 11;
const KIND_KEEPALIVE_PONG: u8 = 12;

/// Class of logical stream carried over the graphical relay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelKind {
    /// Standard private-protocol daemon connection (`OpenChannel`).
    Logical,
    /// Bounded binary image-transfer socket connection (`OpenImageChannel`, SPGR v2+).
    Image,
}

/// One validated outer graphical-relay frame.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Frame {
    Hello,
    HelloAck,
    OpenChannel { channel_id: u32 },
    OpenImageChannel { channel_id: u32 },
    ChannelOpened { channel_id: u32 },
    ChannelRejected { channel_id: u32, reason: String },
    Data { channel_id: u32, bytes: Vec<u8> },
    HalfClose { channel_id: u32 },
    CloseChannel { channel_id: u32 },
    KeepalivePing { nonce: u64 },
    KeepalivePong { nonce: u64 },
    SessionError { reason: String },
}

/// Selects the highest common protocol version between two inclusive ranges.
#[must_use]
pub const fn highest_common_version(
    client_min: u16,
    client_max: u16,
    server_min: u16,
    server_max: u16,
) -> Option<u16> {
    if client_min < MIN_VERSION
        || server_min < MIN_VERSION
        || client_min > client_max
        || server_min > server_max
    {
        return None;
    }
    let low = if client_min > server_min {
        client_min
    } else {
        server_min
    };
    let high = if client_max < server_max {
        client_max
    } else {
        server_max
    };
    if low <= high { Some(high) } else { None }
}

fn validate_supported_version(version: u16) -> Result<()> {
    if !(MIN_VERSION..=MAX_VERSION).contains(&version) {
        bail!("graphical relay version is incompatible");
    }
    Ok(())
}

fn validate_version_range(min_version: u16, max_version: u16) -> Result<()> {
    if min_version < MIN_VERSION || min_version > max_version || max_version > MAX_VERSION {
        bail!("graphical relay version range is invalid");
    }
    Ok(())
}

enum EncodedPayload<'a> {
    Borrowed(&'a [u8]),
    Fixed8([u8; KEEPALIVE_PAYLOAD_BYTES]),
}

impl EncodedPayload<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Fixed8(bytes) => bytes.as_slice(),
        }
    }
}

impl Frame {
    fn parts(&self, version: u16) -> Result<(u8, u32, EncodedPayload<'_>)> {
        validate_supported_version(version)?;
        let (kind, channel_id, payload) = match self {
            Self::Hello => (KIND_HELLO, 0, EncodedPayload::Borrowed(&[][..])),
            Self::HelloAck => (KIND_HELLO_ACK, 0, EncodedPayload::Borrowed(&[][..])),
            Self::OpenChannel { channel_id } => (
                KIND_OPEN_CHANNEL,
                *channel_id,
                EncodedPayload::Borrowed(&[][..]),
            ),
            Self::OpenImageChannel { channel_id } => {
                if version < VERSION_V2 {
                    bail!("graphical relay OpenImageChannel requires version 2");
                }
                (
                    KIND_OPEN_IMAGE_CHANNEL,
                    *channel_id,
                    EncodedPayload::Borrowed(&[][..]),
                )
            }
            Self::ChannelOpened { channel_id } => (
                KIND_CHANNEL_OPENED,
                *channel_id,
                EncodedPayload::Borrowed(&[][..]),
            ),
            Self::ChannelRejected { channel_id, reason } => {
                validate_diagnostic(reason)?;
                (
                    KIND_CHANNEL_REJECTED,
                    *channel_id,
                    EncodedPayload::Borrowed(reason.as_bytes()),
                )
            }
            Self::Data { channel_id, bytes } => {
                if bytes.is_empty() || bytes.len() > MAX_DATA_BYTES {
                    bail!("graphical relay data length is outside bounds");
                }
                (
                    KIND_DATA,
                    *channel_id,
                    EncodedPayload::Borrowed(bytes.as_slice()),
                )
            }
            Self::HalfClose { channel_id } => (
                KIND_HALF_CLOSE,
                *channel_id,
                EncodedPayload::Borrowed(&[][..]),
            ),
            Self::CloseChannel { channel_id } => (
                KIND_CLOSE_CHANNEL,
                *channel_id,
                EncodedPayload::Borrowed(&[][..]),
            ),
            Self::KeepalivePing { nonce } => {
                if version < VERSION_V2 {
                    bail!("graphical relay keepalive requires version 2");
                }
                (
                    KIND_KEEPALIVE_PING,
                    0,
                    EncodedPayload::Fixed8(nonce.to_be_bytes()),
                )
            }
            Self::KeepalivePong { nonce } => {
                if version < VERSION_V2 {
                    bail!("graphical relay keepalive requires version 2");
                }
                (
                    KIND_KEEPALIVE_PONG,
                    0,
                    EncodedPayload::Fixed8(nonce.to_be_bytes()),
                )
            }
            Self::SessionError { reason } => {
                validate_diagnostic(reason)?;
                (
                    KIND_SESSION_ERROR,
                    0,
                    EncodedPayload::Borrowed(reason.as_bytes()),
                )
            }
        };
        validate_channel(kind, channel_id)?;
        Ok((kind, channel_id, payload))
    }
}

fn validate_diagnostic(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > MAX_DIAGNOSTIC_BYTES || value.chars().any(char::is_control)
    {
        bail!("graphical relay diagnostic is outside bounds");
    }
    Ok(())
}

fn validate_channel(kind: u8, channel_id: u32) -> Result<()> {
    let session_frame = matches!(
        kind,
        KIND_HELLO
            | KIND_HELLO_ACK
            | KIND_SESSION_ERROR
            | KIND_KEEPALIVE_PING
            | KIND_KEEPALIVE_PONG
    );
    if session_frame != (channel_id == 0) {
        bail!("graphical relay frame has an invalid channel identity");
    }
    Ok(())
}

/// Writes the client handshake `Hello` advertising an inclusive version range.
///
/// An exact v1 range (`1..=1`) emits the legacy zero-payload v1 `Hello` so v1
/// relays accept it unchanged. Ranges with `max_version >= 2` carry the 4-byte
/// big-endian `(min_version, max_version)` payload under header `max_version`.
///
/// # Errors
///
/// Returns an error for an invalid version range or output failure.
pub async fn write_client_hello<W>(writer: &mut W, min_version: u16, max_version: u16) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    validate_version_range(min_version, max_version)?;
    if max_version == VERSION_V1 {
        write_parts(writer, VERSION_V1, KIND_HELLO, 0, &[]).await
    } else {
        let mut payload = [0_u8; HELLO_RANGE_PAYLOAD_BYTES];
        payload[0..2].copy_from_slice(&min_version.to_be_bytes());
        payload[2..4].copy_from_slice(&max_version.to_be_bytes());
        write_parts(writer, max_version, KIND_HELLO, 0, &payload).await
    }
}

/// Reads the client handshake `Hello`, returning `None` on clean EOF.
///
/// Accepts both the legacy zero-payload v1 `Hello` (returned as `(1, 1)`) and
/// v2+ version-range `Hello` frames carrying `(min_version, max_version)`.
///
/// # Errors
///
/// Returns an error for corrupt, truncated, non-Hello, or out-of-bounds frames.
pub async fn read_client_hello<R>(reader: &mut R) -> Result<Option<(u16, u16)>>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let Some(header) = read_raw_header(reader).await? else {
        return Ok(None);
    };
    if header.version == 0 {
        bail!("graphical relay version is incompatible");
    }
    if header.kind != KIND_HELLO {
        bail!("graphical relay handshake must begin with Hello");
    }
    validate_channel(header.kind, header.channel_id)?;
    if header.version == VERSION_V1 {
        if header.payload_len != 0 {
            bail!("graphical relay payload length is outside bounds");
        }
        return Ok(Some((VERSION_V1, VERSION_V1)));
    }
    if header.payload_len != HELLO_RANGE_PAYLOAD_BYTES {
        bail!("graphical relay payload length is outside bounds");
    }
    let payload = read_exact_payload(reader, HELLO_RANGE_PAYLOAD_BYTES).await?;
    let min_version = u16::from_be_bytes([payload[0], payload[1]]);
    let max_version = u16::from_be_bytes([payload[2], payload[3]]);
    if min_version < MIN_VERSION || min_version > max_version || max_version != header.version {
        bail!("graphical relay version range is invalid");
    }
    Ok(Some((min_version, max_version)))
}

/// Writes the server handshake `HelloAck` committing to `negotiated_version`.
///
/// # Errors
///
/// Returns an error for an unsupported version or output failure.
pub async fn write_server_hello_ack<W>(writer: &mut W, negotiated_version: u16) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    validate_supported_version(negotiated_version)?;
    write_parts(writer, negotiated_version, KIND_HELLO_ACK, 0, &[]).await
}

/// Reads the server handshake `HelloAck` and verifies the negotiated version
/// lies within `min_version..=max_version`.
///
/// # Errors
///
/// Returns an error on EOF, server `SessionError`, incompatible version, or
/// corrupt framing.
pub async fn read_server_hello_ack<R>(
    reader: &mut R,
    min_version: u16,
    max_version: u16,
) -> Result<u16>
where
    R: AsyncRead + Unpin + ?Sized,
{
    validate_version_range(min_version, max_version)?;
    let Some(header) = read_raw_header(reader).await? else {
        bail!("remote graphical relay closed before acknowledging the handshake");
    };
    if header.version == 0 {
        bail!("graphical relay version is incompatible");
    }
    match header.kind {
        KIND_HELLO_ACK => {
            validate_channel(header.kind, header.channel_id)?;
            if header.payload_len != 0 {
                bail!("graphical relay payload length is outside bounds");
            }
            if header.version < min_version || header.version > max_version {
                bail!("graphical relay version is incompatible");
            }
            Ok(header.version)
        }
        KIND_SESSION_ERROR => {
            validate_channel(header.kind, header.channel_id)?;
            if header.payload_len == 0 || header.payload_len > MAX_DIAGNOSTIC_BYTES {
                bail!("graphical relay payload length is outside bounds");
            }
            let payload = read_exact_payload(reader, header.payload_len).await?;
            let reason = decode_diagnostic(&payload)?;
            bail!("remote graphical relay: {reason}");
        }
        _ => bail!("remote graphical relay sent an invalid handshake"),
    }
}

/// Writes one complete bounded v1 frame.
///
/// # Errors
///
/// Returns an error for invalid frame fields or output failure.
pub async fn write_frame<W>(writer: &mut W, frame: &Frame) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    write_frame_versioned(writer, VERSION_V1, frame).await
}

/// Writes one complete bounded frame at a negotiated protocol version.
///
/// # Errors
///
/// Returns an error for an unsupported version, version-disallowed frame kind,
/// invalid frame fields, or output failure.
pub async fn write_frame_versioned<W>(writer: &mut W, version: u16, frame: &Frame) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    let (kind, channel_id, payload) = frame.parts(version)?;
    write_parts(writer, version, kind, channel_id, payload.as_slice()).await
}

/// Writes one v1 data frame without copying its permit-bound payload.
///
/// # Errors
///
/// Returns an error for invalid channel/data bounds or output failure.
pub async fn write_data_frame<W>(writer: &mut W, channel_id: u32, payload: &[u8]) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    write_data_frame_versioned(writer, VERSION_V1, channel_id, payload).await
}

/// Writes one data frame at a negotiated protocol version without copying its
/// permit-bound payload.
///
/// # Errors
///
/// Returns an error for an unsupported version, invalid channel/data bounds, or
/// output failure.
pub async fn write_data_frame_versioned<W>(
    writer: &mut W,
    version: u16,
    channel_id: u32,
    payload: &[u8],
) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    validate_supported_version(version)?;
    if payload.is_empty() || payload.len() > MAX_DATA_BYTES {
        bail!("graphical relay data length is outside bounds");
    }
    validate_channel(KIND_DATA, channel_id)?;
    write_parts(writer, version, KIND_DATA, channel_id, payload).await
}

async fn write_parts<W>(
    writer: &mut W,
    version: u16,
    kind: u8,
    channel_id: u32,
    payload: &[u8],
) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
{
    let payload_len =
        u32::try_from(payload.len()).context("graphical relay payload is too large")?;
    let mut header = [0_u8; HEADER_BYTES];
    header[..4].copy_from_slice(&MAGIC);
    header[4..6].copy_from_slice(&version.to_be_bytes());
    header[6] = kind;
    header[7] = 0;
    header[8..12].copy_from_slice(&channel_id.to_be_bytes());
    header[12..16].copy_from_slice(&payload_len.to_be_bytes());
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct RawHeader {
    version: u16,
    kind: u8,
    channel_id: u32,
    payload_len: usize,
}

async fn read_raw_header<R>(reader: &mut R) -> Result<Option<RawHeader>>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let mut header = [0_u8; HEADER_BYTES];
    let first = reader.read(&mut header[..1]).await?;
    if first == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..]).await.map_err(|error| {
        if error.kind() == ErrorKind::UnexpectedEof {
            anyhow::anyhow!("graphical relay header is truncated")
        } else {
            error.into()
        }
    })?;
    if header[..4] != MAGIC {
        bail!("graphical relay magic is invalid");
    }
    if header[7] != 0 {
        bail!("graphical relay reserved flags are nonzero");
    }
    let version = u16::from_be_bytes(header[4..6].try_into()?);
    let kind = header[6];
    let channel_id = u32::from_be_bytes(header[8..12].try_into()?);
    let payload_len = usize::try_from(u32::from_be_bytes(header[12..16].try_into()?))?;
    Ok(Some(RawHeader {
        version,
        kind,
        channel_id,
        payload_len,
    }))
}

async fn read_exact_payload<R>(reader: &mut R, payload_len: usize) -> Result<Vec<u8>>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let mut payload = vec![0_u8; payload_len];
    reader.read_exact(&mut payload).await.map_err(|error| {
        if error.kind() == ErrorKind::UnexpectedEof {
            anyhow::anyhow!("graphical relay payload is truncated")
        } else {
            error.into()
        }
    })?;
    Ok(payload)
}

fn decode_diagnostic(payload: &[u8]) -> Result<String> {
    let value = std::str::from_utf8(payload).context("graphical relay diagnostic is not UTF-8")?;
    validate_diagnostic(value)?;
    Ok(value.to_owned())
}

/// Reads one complete v1 frame, returning `None` only for clean EOF between frames.
///
/// # Errors
///
/// Returns an error for corrupt, incompatible, truncated, or oversized framing.
pub async fn read_frame<R>(reader: &mut R) -> Result<Option<Frame>>
where
    R: AsyncRead + Unpin + ?Sized,
{
    read_frame_versioned(reader, VERSION_V1).await
}

/// Reads one complete frame at a negotiated protocol version, returning `None`
/// only for clean EOF between frames.
///
/// # Errors
///
/// Returns an error for corrupt, incompatible, version-disallowed, truncated,
/// or oversized framing.
pub async fn read_frame_versioned<R>(reader: &mut R, expected_version: u16) -> Result<Option<Frame>>
where
    R: AsyncRead + Unpin + ?Sized,
{
    validate_supported_version(expected_version)?;
    let Some(header) = read_raw_header(reader).await? else {
        return Ok(None);
    };
    if header.version != expected_version {
        bail!("graphical relay version is incompatible");
    }
    let kind = header.kind;
    let channel_id = header.channel_id;
    let payload_len = header.payload_len;
    let (min_len, max_len) = match kind {
        KIND_DATA => (1, MAX_DATA_BYTES),
        KIND_CHANNEL_REJECTED | KIND_SESSION_ERROR => (1, MAX_DIAGNOSTIC_BYTES),
        KIND_HELLO | KIND_HELLO_ACK | KIND_OPEN_CHANNEL | KIND_CHANNEL_OPENED | KIND_HALF_CLOSE
        | KIND_CLOSE_CHANNEL => (0, 0),
        KIND_OPEN_IMAGE_CHANNEL if expected_version >= VERSION_V2 => (0, 0),
        KIND_KEEPALIVE_PING | KIND_KEEPALIVE_PONG if expected_version >= VERSION_V2 => {
            (KEEPALIVE_PAYLOAD_BYTES, KEEPALIVE_PAYLOAD_BYTES)
        }
        _ => bail!("graphical relay frame kind is invalid"),
    };
    validate_channel(kind, channel_id)?;
    if payload_len < min_len || payload_len > max_len {
        bail!("graphical relay payload length is outside bounds");
    }
    let payload = read_exact_payload(reader, payload_len).await?;
    Ok(Some(match kind {
        KIND_HELLO => Frame::Hello,
        KIND_HELLO_ACK => Frame::HelloAck,
        KIND_OPEN_CHANNEL => Frame::OpenChannel { channel_id },
        KIND_OPEN_IMAGE_CHANNEL => Frame::OpenImageChannel { channel_id },
        KIND_CHANNEL_OPENED => Frame::ChannelOpened { channel_id },
        KIND_CHANNEL_REJECTED => Frame::ChannelRejected {
            channel_id,
            reason: decode_diagnostic(&payload)?,
        },
        KIND_DATA => Frame::Data {
            channel_id,
            bytes: payload,
        },
        KIND_HALF_CLOSE => Frame::HalfClose { channel_id },
        KIND_CLOSE_CHANNEL => Frame::CloseChannel { channel_id },
        KIND_KEEPALIVE_PING => Frame::KeepalivePing {
            nonce: u64::from_be_bytes(payload.as_slice().try_into()?),
        },
        KIND_KEEPALIVE_PONG => Frame::KeepalivePong {
            nonce: u64::from_be_bytes(payload.as_slice().try_into()?),
        },
        KIND_SESSION_ERROR => Frame::SessionError {
            reason: decode_diagnostic(&payload)?,
        },
        _ => unreachable!("validated frame kind"),
    }))
}

/// Allocates monotonically increasing nonzero channel identities without reuse.
#[derive(Debug, Default)]
pub struct ChannelIdAllocator {
    last: u32,
}

impl ChannelIdAllocator {
    /// Returns the next session-unique channel ID.
    ///
    /// # Errors
    ///
    /// Returns an error after exhausting the nonzero `u32` identity space.
    pub fn allocate(&mut self) -> Result<u32> {
        self.last = self
            .last
            .checked_add(1)
            .context("graphical relay channel ID space exhausted")?;
        Ok(self.last)
    }

    pub(crate) const fn last_issued(&self) -> u32 {
        self.last
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fragmented_and_coalesced_frames_round_trip() {
        let frames = [
            Frame::Hello,
            Frame::OpenChannel { channel_id: 1 },
            Frame::Data {
                channel_id: 1,
                bytes: vec![7; MAX_DATA_BYTES],
            },
            Frame::HalfClose { channel_id: 1 },
        ];
        let (mut encoded_writer, mut encoded_reader) = tokio::io::duplex(128 * 1024);
        let writer = tokio::spawn(async move {
            for frame in frames {
                write_frame(&mut encoded_writer, &frame).await.unwrap();
            }
        });
        assert_eq!(
            read_frame(&mut encoded_reader).await.unwrap(),
            Some(Frame::Hello)
        );
        assert_eq!(
            read_frame(&mut encoded_reader).await.unwrap(),
            Some(Frame::OpenChannel { channel_id: 1 })
        );
        assert!(matches!(
            read_frame(&mut encoded_reader).await.unwrap(),
            Some(Frame::Data { channel_id: 1, bytes }) if bytes.len() == MAX_DATA_BYTES
        ));
        assert_eq!(
            read_frame(&mut encoded_reader).await.unwrap(),
            Some(Frame::HalfClose { channel_id: 1 })
        );
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn decoder_accepts_a_frame_fragmented_across_single_byte_capacity() {
        let (mut writer, mut reader) = tokio::io::duplex(1);
        let send = tokio::spawn(async move {
            write_frame(
                &mut writer,
                &Frame::Data {
                    channel_id: 9,
                    bytes: b"fragmented".to_vec(),
                },
            )
            .await
            .unwrap();
        });
        assert_eq!(
            read_frame(&mut reader).await.unwrap(),
            Some(Frame::Data {
                channel_id: 9,
                bytes: b"fragmented".to_vec(),
            })
        );
        send.await.unwrap();
    }

    #[tokio::test]
    async fn invalid_magic_version_flags_and_lengths_fail_closed() {
        let valid = |kind: u8, channel: u32, length: u32| {
            let mut header = [0_u8; HEADER_BYTES];
            header[..4].copy_from_slice(&MAGIC);
            header[4..6].copy_from_slice(&VERSION.to_be_bytes());
            header[6] = kind;
            header[8..12].copy_from_slice(&channel.to_be_bytes());
            header[12..16].copy_from_slice(&length.to_be_bytes());
            header
        };
        let mut cases = Vec::new();
        let mut magic = valid(KIND_HELLO, 0, 0);
        magic[0] ^= 1;
        cases.push(magic);
        let mut version = valid(KIND_HELLO, 0, 0);
        version[5] = VERSION.to_be_bytes()[1].saturating_add(1);
        cases.push(version);
        let mut flags = valid(KIND_HELLO, 0, 0);
        flags[7] = 1;
        cases.push(flags);
        cases.push(valid(
            KIND_DATA,
            1,
            u32::try_from(MAX_DATA_BYTES + 1).unwrap(),
        ));
        cases.push(valid(KIND_OPEN_CHANNEL, 0, 0));
        for bytes in cases {
            let mut input = &bytes[..];
            assert!(read_frame(&mut input).await.is_err());
        }
    }

    #[test]
    fn channel_ids_are_nonzero_monotonic_and_frames_enforce_identity() {
        let mut allocator = ChannelIdAllocator::default();
        assert_eq!(allocator.allocate().unwrap(), 1);
        assert_eq!(allocator.allocate().unwrap(), 2);
        assert!(
            Frame::OpenChannel { channel_id: 0 }
                .parts(VERSION_V1)
                .is_err()
        );
        assert!(
            Frame::OpenImageChannel { channel_id: 1 }
                .parts(VERSION_V1)
                .is_err()
        );
        assert!(
            Frame::OpenImageChannel { channel_id: 0 }
                .parts(VERSION_V2)
                .is_err()
        );
        assert!(
            Frame::OpenImageChannel { channel_id: 1 }
                .parts(VERSION_V2)
                .is_ok()
        );
        assert!(Frame::KeepalivePing { nonce: 7 }.parts(VERSION_V1).is_err());
        assert!(Frame::KeepalivePing { nonce: 7 }.parts(VERSION_V2).is_ok());
        assert!(
            Frame::SessionError {
                reason: "bounded".into()
            }
            .parts(VERSION_V1)
            .is_ok()
        );
    }

    #[test]
    fn highest_common_version_handles_overlapping_and_disjoint_ranges() {
        assert_eq!(highest_common_version(1, 1, 1, 2), Some(1));
        assert_eq!(highest_common_version(1, 2, 1, 2), Some(2));
        assert_eq!(highest_common_version(1, 2, 1, 1), Some(1));
        assert_eq!(highest_common_version(2, 2, 1, 2), Some(2));
        assert_eq!(highest_common_version(1, 3, 1, 2), Some(2));
        assert_eq!(highest_common_version(2, 2, 1, 1), None);
        assert_eq!(highest_common_version(3, 3, 1, 2), None);
        assert_eq!(highest_common_version(0, 2, 1, 2), None);
        assert_eq!(highest_common_version(2, 1, 1, 2), None);
    }

    #[tokio::test]
    async fn client_and_server_handshake_round_trips_v1_and_v2_and_rejects_malformed() {
        // Legacy v1 offer
        let (mut writer, mut reader) = tokio::io::duplex(256);
        write_client_hello(&mut writer, VERSION_V1, VERSION_V1)
            .await
            .unwrap();
        assert_eq!(read_client_hello(&mut reader).await.unwrap(), Some((1, 1)));
        write_server_hello_ack(&mut writer, VERSION_V1)
            .await
            .unwrap();
        assert_eq!(
            read_server_hello_ack(&mut reader, VERSION_V1, VERSION_V1)
                .await
                .unwrap(),
            VERSION_V1
        );

        // v1..=v2 offer negotiated to v2
        write_client_hello(&mut writer, VERSION_V1, VERSION_V2)
            .await
            .unwrap();
        assert_eq!(read_client_hello(&mut reader).await.unwrap(), Some((1, 2)));
        write_server_hello_ack(&mut writer, VERSION_V2)
            .await
            .unwrap();
        assert_eq!(
            read_server_hello_ack(&mut reader, VERSION_V1, VERSION_V2)
                .await
                .unwrap(),
            VERSION_V2
        );

        // v1..=v2 offer downgraded by server to v1
        write_server_hello_ack(&mut writer, VERSION_V1)
            .await
            .unwrap();
        assert_eq!(
            read_server_hello_ack(&mut reader, VERSION_V1, VERSION_V2)
                .await
                .unwrap(),
            VERSION_V1
        );

        // Server picking a version outside the client's offered range fails closed.
        write_server_hello_ack(&mut writer, VERSION_V1)
            .await
            .unwrap();
        assert!(
            read_server_hello_ack(&mut reader, VERSION_V2, VERSION_V2)
                .await
                .is_err()
        );

        // Server returning SessionError during handshake propagates its diagnostic.
        write_frame_versioned(
            &mut writer,
            VERSION_V2,
            &Frame::SessionError {
                reason: "graphical relay version is incompatible".to_owned(),
            },
        )
        .await
        .unwrap();
        let error = read_server_hello_ack(&mut reader, VERSION_V1, VERSION_V2)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("graphical relay version is incompatible")
        );

        // Malformed v2 Hello with wrong length, inverted range, or header mismatch fails closed.
        let make_hello = |version: u16, payload: &[u8]| {
            let mut bytes = Vec::with_capacity(HEADER_BYTES + payload.len());
            bytes.extend_from_slice(&MAGIC);
            bytes.extend_from_slice(&version.to_be_bytes());
            bytes.push(KIND_HELLO);
            bytes.push(0);
            bytes.extend_from_slice(&0_u32.to_be_bytes());
            bytes.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
            bytes.extend_from_slice(payload);
            bytes
        };
        for invalid in [
            make_hello(0, &[]),
            make_hello(1, &[0, 1, 0, 1]),
            make_hello(2, &[]),
            make_hello(2, &[0, 1, 0]),
            make_hello(2, &[0, 0, 0, 2]),
            make_hello(2, &[0, 2, 0, 1]),
            make_hello(2, &[0, 1, 0, 3]),
        ] {
            let mut slice = invalid.as_slice();
            assert!(read_client_hello(&mut slice).await.is_err());
        }

        // Future v3 client offering 1..=3 is parsed cleanly by read_client_hello.
        let future = make_hello(3, &[0, 1, 0, 3]);
        let mut slice = future.as_slice();
        assert_eq!(read_client_hello(&mut slice).await.unwrap(), Some((1, 3)));
    }

    #[tokio::test]
    async fn v2_only_frames_round_trip_on_v2_and_fail_closed_on_v1() {
        let frames = [
            Frame::OpenImageChannel { channel_id: 5 },
            Frame::KeepalivePing {
                nonce: 0x0123_4567_89ab_cdef,
            },
            Frame::KeepalivePong {
                nonce: 0x0123_4567_89ab_cdef,
            },
        ];
        let (mut writer, mut reader) = tokio::io::duplex(4096);
        for frame in &frames {
            write_frame_versioned(&mut writer, VERSION_V2, frame)
                .await
                .unwrap();
        }
        for expected in &frames {
            assert_eq!(
                read_frame_versioned(&mut reader, VERSION_V2).await.unwrap(),
                Some(expected.clone())
            );
        }

        // Every v2-only frame kind stamped with version 1 is rejected by a v1 decoder.
        let make_header = |version: u16, kind: u8, channel: u32, payload: &[u8]| {
            let mut bytes = Vec::with_capacity(HEADER_BYTES + payload.len());
            bytes.extend_from_slice(&MAGIC);
            bytes.extend_from_slice(&version.to_be_bytes());
            bytes.push(kind);
            bytes.push(0);
            bytes.extend_from_slice(&channel.to_be_bytes());
            bytes.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
            bytes.extend_from_slice(payload);
            bytes
        };
        for invalid_v1 in [
            make_header(VERSION_V1, KIND_OPEN_IMAGE_CHANNEL, 1, &[]),
            make_header(VERSION_V1, KIND_KEEPALIVE_PING, 0, &[0; 8]),
            make_header(VERSION_V1, KIND_KEEPALIVE_PONG, 0, &[0; 8]),
        ] {
            let mut slice = invalid_v1.as_slice();
            assert!(read_frame_versioned(&mut slice, VERSION_V1).await.is_err());
        }

        // Malformed v2 frames (wrong channel id or wrong payload length) fail closed.
        for invalid_v2 in [
            make_header(VERSION_V2, KIND_OPEN_IMAGE_CHANNEL, 0, &[]),
            make_header(VERSION_V2, KIND_OPEN_IMAGE_CHANNEL, 1, &[1]),
            make_header(VERSION_V2, KIND_KEEPALIVE_PING, 1, &[0; 8]),
            make_header(VERSION_V2, KIND_KEEPALIVE_PING, 0, &[0; 7]),
            make_header(VERSION_V2, KIND_KEEPALIVE_PING, 0, &[0; 9]),
            make_header(VERSION_V2, KIND_KEEPALIVE_PONG, 1, &[0; 8]),
            make_header(VERSION_V2, KIND_KEEPALIVE_PONG, 0, &[]),
        ] {
            let mut slice = invalid_v2.as_slice();
            assert!(read_frame_versioned(&mut slice, VERSION_V2).await.is_err());
        }
    }
}
