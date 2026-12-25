use serde::{Deserialize, Serialize};
use std::collections::hash_map::RandomState;
use std::fmt;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default UDP port for LAN peer discovery broadcasts.
pub const DISCOVERY_PORT: u16 = 45800;
/// Default UDP port for real-time audio packets and RTT ping/pong.
pub const AUDIO_PORT: u16 = 45801;
/// Default TCP port for file/folder transfers and quick text/clipboard pushes.
pub const FILE_PORT: u16 = 45802;

/// 2-byte magic prefix for UDP audio/ping packets.
pub const AUDIO_MAGIC: [u8; 2] = *b"LB";
/// Fixed 16-byte binary header length for UDP audio/ping packets.
pub const AUDIO_HEADER_LEN: usize = 16;

/// Canonical PCM audio sample rate (Hz).
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;

/// UDP stream IDs.
pub const STREAM_SYS_AUDIO: u8 = 1; // System audio: stereo 48kHz i16
pub const STREAM_MIC_AUDIO: u8 = 2; // Microphone: mono 48kHz i16
pub const STREAM_PING: u8 = 3; // RTT probe request
pub const STREAM_PONG: u8 = 4; // RTT probe reply

/// Maximum UDP audio datagram size we accept (16-byte header + up to 2040 i16 samples).
pub const MAX_UDP_PACKET_BYTES: usize = 4096;

/// 4-byte stream magic written at the start of every TCP file/clip connection.
pub const TCP_MAGIC: [u8; 4] = *b"LBF1";
/// File transfer streaming chunk size (256 KiB).
pub const FILE_CHUNK_SIZE: usize = 256 * 1024;
/// Upper bound for `MSG_OFFER` JSON frames over TCP (4 MiB).
pub const MAX_OFFER_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound for `MSG_TEXT_CLIP` JSON frames over TCP (256 KiB).
pub const MAX_TEXT_CLIP_FRAME_BYTES: usize = 256 * 1024;
/// Upper bound for `MSG_FILE_HEADER` JSON frames over TCP (64 KiB).
pub const MAX_FILE_HEADER_FRAME_BYTES: usize = 64 * 1024;
/// Upper bound for small control/error frames (`MSG_ERROR`, etc.) over TCP (16 KiB).
pub const MAX_CONTROL_FRAME_BYTES: usize = 16 * 1024;
/// Upper bound for a single binary file chunk frame over TCP (2 MiB).
pub const MAX_CHUNK_FRAME_BYTES: usize = 2 * 1024 * 1024;
/// Initial allocation ceiling for incremental TCP frame reads (prevents header-length RAM amplification).
const INITIAL_FRAME_ALLOC_CAP: usize = 8 * 1024;

/// Framed TCP message type discriminants.
pub const MSG_OFFER: u8 = 1;
pub const MSG_ACCEPT: u8 = 2;
pub const MSG_REJECT: u8 = 3;
pub const MSG_FILE_HEADER: u8 = 4;
pub const MSG_FILE_CHUNK: u8 = 5;
pub const MSG_TRANSFER_DONE: u8 = 6;
pub const MSG_CANCEL: u8 = 7;
pub const MSG_TEXT_CLIP: u8 = 8;
pub const MSG_ERROR: u8 = 9;

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Errors returned by packet codecs and path validation helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    PacketTooShort { actual: usize, expected_min: usize },
    InvalidMagic([u8; 2]),
    UnknownStreamId(u8),
    PayloadLengthMismatch { actual: usize, expected: usize },
    TooManySamples(usize),
    BufferTooSmall { needed: usize, available: usize },
    InvalidPath(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PacketTooShort { actual, expected_min } => {
                write!(f, "packet too short: {actual} bytes (need at least {expected_min})")
            }
            Self::InvalidMagic(m) => write!(f, "invalid packet magic: {m:?}"),
            Self::UnknownStreamId(id) => write!(f, "unknown stream id: {id}"),
            Self::PayloadLengthMismatch { actual, expected } => {
                write!(f, "payload length mismatch: got {actual} bytes, expected {expected}")
            }
            Self::TooManySamples(n) => write!(f, "too many samples for u16 header: {n}"),
            Self::BufferTooSmall { needed, available } => {
                write!(f, "output buffer too small: need {needed}, have {available}")
            }
            Self::InvalidPath(reason) => write!(f, "invalid relative path: {reason}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Compact 16-byte binary header for UDP audio and ping/pong packets.
///
/// Wire layout (all integers little-endian):
/// - `0..2`:   `magic` (`b"LB"`)
/// - `2`:      `stream_id` (`1`=sys stereo, `2`=mic mono, `3`=ping, `4`=pong)
/// - `3`:      `flags`
/// - `4..8`:   `seq` (`u32`)
/// - `8..12`:  `timestamp_ms` (`u32`)
/// - `12..14`: `sample_count` (`u16`, number of `i16` samples following header)
/// - `14`:     `channels` (`u8`)
/// - `15`:     `reserved` (`u8`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPacketHeader {
    pub magic: [u8; 2],
    pub stream_id: u8,
    pub flags: u8,
    pub seq: u32,
    pub timestamp_ms: u32,
    pub sample_count: u16,
    pub channels: u8,
    pub reserved: u8,
}

impl AudioPacketHeader {
    pub fn new(
        stream_id: u8,
        flags: u8,
        seq: u32,
        timestamp_ms: u32,
        sample_count: u16,
        channels: u8,
    ) -> Self {
        Self {
            magic: AUDIO_MAGIC,
            stream_id,
            flags,
            seq,
            timestamp_ms,
            sample_count,
            channels,
            reserved: 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; AUDIO_HEADER_LEN] {
        let mut out = [0u8; AUDIO_HEADER_LEN];
        out[0] = self.magic[0];
        out[1] = self.magic[1];
        out[2] = self.stream_id;
        out[3] = self.flags;
        out[4..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..12].copy_from_slice(&self.timestamp_ms.to_le_bytes());
        out[12..14].copy_from_slice(&self.sample_count.to_le_bytes());
        out[14] = self.channels;
        out[15] = self.reserved;
        out
    }

    pub fn from_bytes(buf: &[u8]) -> Result<Self, ProtocolError> {
        if buf.len() < AUDIO_HEADER_LEN {
            return Err(ProtocolError::PacketTooShort {
                actual: buf.len(),
                expected_min: AUDIO_HEADER_LEN,
            });
        }
        let magic = [buf[0], buf[1]];
        if magic != AUDIO_MAGIC {
            return Err(ProtocolError::InvalidMagic(magic));
        }
        let stream_id = buf[2];
        if !(STREAM_SYS_AUDIO..=STREAM_PONG).contains(&stream_id) {
            return Err(ProtocolError::UnknownStreamId(stream_id));
        }
        let flags = buf[3];
        let seq = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let timestamp_ms = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let sample_count = u16::from_le_bytes([buf[12], buf[13]]);
        let channels = buf[14];
        let reserved = buf[15];

        Ok(Self {
            magic,
            stream_id,
            flags,
            seq,
            timestamp_ms,
            sample_count,
            channels,
            reserved,
        })
    }
}

/// Encodes an audio or ping/pong packet into a caller-provided slice without heap allocations.
/// Returns the total encoded length in bytes.
pub fn encode_audio_packet_into_slice(
    stream_id: u8,
    flags: u8,
    seq: u32,
    timestamp_ms: u32,
    channels: u8,
    samples: &[i16],
    out: &mut [u8],
) -> Result<usize, ProtocolError> {
    if samples.len() > u16::MAX as usize {
        return Err(ProtocolError::TooManySamples(samples.len()));
    }
    let total_len = AUDIO_HEADER_LEN + samples.len() * 2;
    if out.len() < total_len {
        return Err(ProtocolError::BufferTooSmall {
            needed: total_len,
            available: out.len(),
        });
    }
    let header = AudioPacketHeader::new(
        stream_id,
        flags,
        seq,
        timestamp_ms,
        samples.len() as u16,
        channels,
    );
    out[..AUDIO_HEADER_LEN].copy_from_slice(&header.to_bytes());
    let mut offset = AUDIO_HEADER_LEN;
    for &sample in samples {
        let bytes = sample.to_le_bytes();
        out[offset] = bytes[0];
        out[offset + 1] = bytes[1];
        offset += 2;
    }
    Ok(total_len)
}

/// Encodes an audio or ping/pong packet into a reusable `Vec<u8>`.
pub fn encode_audio_packet_into(
    stream_id: u8,
    flags: u8,
    seq: u32,
    timestamp_ms: u32,
    channels: u8,
    samples: &[i16],
    out: &mut Vec<u8>,
) -> Result<(), ProtocolError> {
    if samples.len() > u16::MAX as usize {
        return Err(ProtocolError::TooManySamples(samples.len()));
    }
    let total_len = AUDIO_HEADER_LEN + samples.len() * 2;
    out.clear();
    out.resize(total_len, 0);
    encode_audio_packet_into_slice(
        stream_id,
        flags,
        seq,
        timestamp_ms,
        channels,
        samples,
        out.as_mut_slice(),
    )?;
    Ok(())
}

/// Convenience function returning a freshly allocated packet byte vector.
pub fn encode_audio_packet(
    stream_id: u8,
    flags: u8,
    seq: u32,
    timestamp_ms: u32,
    channels: u8,
    samples: &[i16],
) -> Result<Vec<u8>, ProtocolError> {
    let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + samples.len() * 2);
    encode_audio_packet_into(
        stream_id,
        flags,
        seq,
        timestamp_ms,
        channels,
        samples,
        &mut out,
    )?;
    Ok(out)
}

/// Decodes a UDP audio or ping/pong datagram into its header and little-endian `i16` samples.
pub fn decode_audio_packet(buf: &[u8]) -> Result<(AudioPacketHeader, Vec<i16>), ProtocolError> {
    let header = AudioPacketHeader::from_bytes(buf)?;
    let expected_len = AUDIO_HEADER_LEN + (header.sample_count as usize) * 2;
    if buf.len() != expected_len {
        return Err(ProtocolError::PayloadLengthMismatch {
            actual: buf.len(),
            expected: expected_len,
        });
    }
    let mut samples = Vec::with_capacity(header.sample_count as usize);
    let payload = &buf[AUDIO_HEADER_LEN..];
    for chunk in payload.chunks_exact(2) {
        samples.push(i16::from_le_bytes([chunk[0], chunk[1]]));
    }
    Ok((header, samples))
}

/// JSON beacon broadcast over UDP port 45800 for LAN peer discovery.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveryBeacon {
    pub device_id: String,
    pub hostname: String,
    pub audio_port: u16,
    pub file_port: u16,
    pub sending_sys: bool,
    pub sending_mic: bool,
}

/// Single file entry advertised in a `TransferOffer`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OfferFileEntry {
    pub rel_path: String,
    pub size: u64,
}

/// Initial file/folder batch offer sent over TCP (`MSG_OFFER`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransferOffer {
    pub transfer_id: String,
    pub from_host: String,
    pub batch_name: String,
    pub files: Vec<OfferFileEntry>,
    pub total_bytes: u64,
}

/// Per-file header preceding its streamed `MSG_FILE_CHUNK` frames (`MSG_FILE_HEADER`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileHeaderMessage {
    pub file_index: usize,
    pub rel_path: String,
    pub size: u64,
}

/// Quick clipboard / text snippet pushed over TCP (`MSG_TEXT_CLIP`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TextClipMessage {
    pub id: String,
    pub from_host: String,
    pub text: String,
    pub timestamp_ms: u64,
}

/// Error payload sent over TCP (`MSG_ERROR`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ErrorMessage {
    pub message: String,
}

/// Writes the 4-byte TCP stream magic header.
pub fn write_tcp_magic(w: &mut impl Write) -> io::Result<()> {
    w.write_all(&TCP_MAGIC)
}

/// Reads and validates the 4-byte TCP stream magic header.
pub fn read_tcp_magic(r: &mut impl Read) -> io::Result<()> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if magic != TCP_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid TCP stream magic: {magic:?}"),
        ));
    }
    Ok(())
}

/// Writes one framed TCP message: `[msg_type: u8][payload_len: u32 LE][payload]`.
pub fn write_frame(w: &mut impl Write, msg_type: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame payload exceeds u32"))?;
    let mut hdr = [0u8; 5];
    hdr[0] = msg_type;
    hdr[1..5].copy_from_slice(&len.to_le_bytes());
    w.write_all(&hdr)?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    Ok(())
}

/// Writes a JSON-serialized control frame over TCP.
pub fn write_json_frame<T: Serialize>(
    w: &mut impl Write,
    msg_type: u8,
    value: &T,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_frame(w, msg_type, &bytes)
}

/// Reads only the 5-byte framed TCP message header (`[msg_type: u8][payload_len: u32 LE]`).
pub fn read_frame_header(r: &mut impl Read) -> io::Result<(u8, usize)> {
    let mut hdr = [0u8; 5];
    r.read_exact(&mut hdr)?;
    let msg_type = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    Ok((msg_type, len))
}

/// Reads an exact `len`-byte payload incrementally using `Read::take` + `read_to_end` with a
/// bounded initial buffer so an unauthenticated/truncated oversized header cannot force large
/// upfront memory allocation.
pub fn read_frame_payload(r: &mut impl Read, len: usize) -> io::Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut payload = Vec::with_capacity(len.min(INITIAL_FRAME_ALLOC_CAP));
    r.take(len as u64).read_to_end(&mut payload)?;
    if payload.len() != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!(
                "truncated frame payload: received {} bytes, expected {len}",
                payload.len()
            ),
        ));
    }
    Ok(payload)
}

/// Reads one framed TCP message incrementally, enforcing `max_len` before reading payload bytes.
pub fn read_frame(r: &mut impl Read, max_len: usize) -> io::Result<(u8, Vec<u8>)> {
    let (msg_type, len) = read_frame_header(r)?;
    if len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame length {len} exceeds maximum {max_len}"),
        ));
    }
    let payload = read_frame_payload(r, len)?;
    Ok((msg_type, payload))
}

/// Returns `true` if `ch` is a Unicode bidirectional override/embedding/isolate/mark character
/// capable of spoofing filenames or displayed text.
pub fn is_bidi_control_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
    )
}

/// Sanitizes an untrusted single-line display string (e.g. remote hostname or batch title),
/// removing ASCII control characters and Unicode Bidi controls and bounding character length.
pub fn sanitize_display_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|&c| (c as u32) >= 0x20 && c != '\x7F' && !is_bidi_control_char(c))
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Returns `true` only for RFC1918 private LAN, link-local (APIPA / direct Ethernet), or loopback
/// IP addresses. Rejects public internet, multicast, broadcast, and unspecified addresses.
pub fn is_allowed_lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_unspecified()
                && !v4.is_broadcast()
                && !v4.is_multicast()
                && (v4.is_private() || v4.is_link_local() || v4.is_loopback())
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            if v6.is_loopback() {
                return true;
            }
            let first = v6.segments()[0];
            // Unique Local Address (fc00::/7) or Unicast Link-Local (fe80::/10)
            (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

/// Validates and sanitizes an untrusted relative file path received over the network.
///
/// Rejects:
/// - Empty paths or NUL bytes
/// - Absolute paths (`/foo`, `\foo`, UNC `\\server\share`)
/// - Drive prefixes (`C:\foo`, `C:foo`) and NTFS alternate data streams (`foo:bar`)
/// - Parent/current directory traversal segments (`..`, `.`)
/// - Windows forbidden filename characters (`< > : " | ? *` and ASCII control chars `< 0x20`)
/// - Segments ending with trailing spaces or dots (`.`, ` `)
/// - Windows reserved DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`)
pub fn sanitize_rel_path(raw: &str) -> Result<PathBuf, ProtocolError> {
    if raw.is_empty() {
        return Err(ProtocolError::InvalidPath("empty path".to_string()));
    }
    if raw.contains('\0') {
        return Err(ProtocolError::InvalidPath("contains NUL byte".to_string()));
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(ProtocolError::InvalidPath(
            "absolute or UNC path not allowed".to_string(),
        ));
    }
    if raw.contains(':') {
        return Err(ProtocolError::InvalidPath(
            "drive prefix or colon not allowed".to_string(),
        ));
    }

    let mut clean = PathBuf::new();
    for segment in raw.split(|c| c == '/' || c == '\\') {
        if segment.is_empty() {
            return Err(ProtocolError::InvalidPath(
                "empty path segment".to_string(),
            ));
        }
        if segment == "." || segment == ".." {
            return Err(ProtocolError::InvalidPath(format!(
                "traversal segment '{segment}' not allowed"
            )));
        }
        if segment.ends_with('.') || segment.ends_with(' ') {
            return Err(ProtocolError::InvalidPath(format!(
                "segment '{segment}' ends with dot or space"
            )));
        }
        for ch in segment.chars() {
            if (ch as u32) < 0x20
                || ch == '\x7F'
                || is_bidi_control_char(ch)
                || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                return Err(ProtocolError::InvalidPath(format!(
                    "forbidden character '{ch}' in segment '{segment}'"
                )));
            }
        }
        if is_windows_reserved_name(segment) {
            return Err(ProtocolError::InvalidPath(format!(
                "Windows reserved device name '{segment}'"
            )));
        }
        // Double-check with std::path::Path component parser.
        let mut comps = Path::new(segment).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => {}
            _ => {
                return Err(ProtocolError::InvalidPath(format!(
                    "non-normal path component '{segment}'"
                )));
            }
        }
        clean.push(segment);
    }

    if clean.as_os_str().is_empty() || clean.is_absolute() {
        return Err(ProtocolError::InvalidPath(
            "resolved path is empty or absolute".to_string(),
        ));
    }

    Ok(clean)
}

fn is_windows_reserved_name(segment: &str) -> bool {
    let stem = segment
        .split('.')
        .next()
        .unwrap_or(segment)
        .trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Returns a non-colliding destination path. If `dest` does not exist, returns `dest` as-is;
/// otherwise appends ` (1)`, ` (2)`, ... before the file extension (e.g. `foo (1).txt`).
pub fn unique_destination_path(dest: &Path) -> PathBuf {
    if !dest.exists() {
        return dest.to_path_buf();
    }
    let parent = dest.parent().unwrap_or_else(|| Path::new(""));
    let stem = dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let ext = dest.extension().map(|e| e.to_string_lossy().into_owned());

    let mut index: u64 = 1;
    loop {
        let candidate_name = match &ext {
            Some(ext_str) => format!("{stem} ({index}).{ext_str}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = parent.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
        index = index.saturating_add(1);
    }
}

/// Current Unix epoch time in milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Generates a lightweight unpredictable unique ID string using OS-seeded SipHash
/// without external crates or leaking raw PID / boot timestamps on the wire.
pub fn generate_unique_id(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);

    let s1 = RandomState::new();
    let mut h1 = s1.build_hasher();
    prefix.hash(&mut h1);
    pid.hash(&mut h1);
    nanos.hash(&mut h1);
    seq.hash(&mut h1);
    let a = h1.finish();

    let s2 = RandomState::new();
    let mut h2 = s2.build_hasher();
    a.hash(&mut h2);
    seq.hash(&mut h2);
    let b = h2.finish();

    format!("{prefix}-{a:016x}{:08x}", (b & 0xffff_ffff) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_audio_packet_encode_decode_stereo_and_mono() {
        let samples: Vec<i16> = (0..480)
            .map(|i| ((i as i32 * 137) % 65535 - 32768) as i16)
            .collect();
        let pkt = encode_audio_packet(STREAM_SYS_AUDIO, 0x05, 42, 123_456, 2, &samples)
            .expect("encode stereo");
        assert_eq!(pkt.len(), AUDIO_HEADER_LEN + 480 * 2);
        assert_eq!(&pkt[0..2], b"LB");

        let (hdr, decoded) = decode_audio_packet(&pkt).expect("decode stereo");
        assert_eq!(hdr.magic, AUDIO_MAGIC);
        assert_eq!(hdr.stream_id, STREAM_SYS_AUDIO);
        assert_eq!(hdr.flags, 0x05);
        assert_eq!(hdr.seq, 42);
        assert_eq!(hdr.timestamp_ms, 123_456);
        assert_eq!(hdr.sample_count, 480);
        assert_eq!(hdr.channels, 2);
        assert_eq!(hdr.reserved, 0);
        assert_eq!(decoded, samples);

        let mic_samples: Vec<i16> = (-120..120).map(|i| i * 200).collect();
        let mut stack_buf = [0u8; 1024];
        let written = encode_audio_packet_into_slice(
            STREAM_MIC_AUDIO,
            0,
            999,
            777_888,
            1,
            &mic_samples,
            &mut stack_buf,
        )
        .expect("encode mono stack");
        assert_eq!(written, AUDIO_HEADER_LEN + 240 * 2);

        let (mic_hdr, mic_decoded) = decode_audio_packet(&stack_buf[..written]).expect("decode");
        assert_eq!(mic_hdr.stream_id, STREAM_MIC_AUDIO);
        assert_eq!(mic_hdr.seq, 999);
        assert_eq!(mic_hdr.channels, 1);
        assert_eq!(mic_decoded, mic_samples);
    }

    #[test]
    fn test_audio_packet_ping_pong_and_errors() {
        let ping = encode_audio_packet(STREAM_PING, 0, 7, 5000, 0, &[]).expect("encode ping");
        assert_eq!(ping.len(), AUDIO_HEADER_LEN);
        let (hdr, samples) = decode_audio_packet(&ping).expect("decode ping");
        assert_eq!(hdr.stream_id, STREAM_PING);
        assert_eq!(hdr.seq, 7);
        assert_eq!(hdr.timestamp_ms, 5000);
        assert!(samples.is_empty());

        // Bad magic
        let mut bad = ping.clone();
        bad[0] = b'X';
        assert!(matches!(
            decode_audio_packet(&bad),
            Err(ProtocolError::InvalidMagic([b'X', b'B']))
        ));

        // Truncated header
        assert!(matches!(
            decode_audio_packet(&ping[..8]),
            Err(ProtocolError::PacketTooShort { .. })
        ));

        // Unknown stream id
        let mut bad_stream = ping.clone();
        bad_stream[2] = 99;
        assert!(matches!(
            decode_audio_packet(&bad_stream),
            Err(ProtocolError::UnknownStreamId(99))
        ));

        // Length mismatch
        let mut extra = ping.clone();
        extra.push(0);
        assert!(matches!(
            decode_audio_packet(&extra),
            Err(ProtocolError::PayloadLengthMismatch { .. })
        ));
    }

    #[test]
    fn test_sanitize_rel_path_valid_and_blocked() {
        // Valid paths including nested folders and Chinese UTF-8 names
        assert_eq!(
            sanitize_rel_path("notes.txt").unwrap(),
            PathBuf::from("notes.txt")
        );
        assert_eq!(
            sanitize_rel_path("dir/sub/测试文档 (1).docx").unwrap(),
            PathBuf::from("dir").join("sub").join("测试文档 (1).docx")
        );
        assert_eq!(
            sanitize_rel_path("folder\\nested\\file.bin").unwrap(),
            PathBuf::from("folder").join("nested").join("file.bin")
        );

        // Dangerous / invalid paths MUST be rejected
        let invalid_cases = [
            "",
            "..",
            "../secret.txt",
            "a/../../b.txt",
            "./file.txt",
            "/etc/passwd",
            "\\Windows\\System32\\cmd.exe",
            "\\\\server\\share\\file.txt",
            "C:\\Windows\\win.ini",
            "D:relative.txt",
            "file.txt:ads",
            "bad<char>.txt",
            "bad|pipe.txt",
            "bad?mark.txt",
            "bad*star.txt",
            "bad\"quote.txt",
            "ctrl\x07bell.txt",
            "del\x7Fchar.txt",
            "nul\0byte.txt",
            "trailing_dot.",
            "trailing_space ",
            "CON",
            "con.txt",
            "CON .txt",
            "NUL   .log",
            "aux .doc",
            "sub/NUL.tar.gz",
            "COM1",
            "lpt9.log",
            "invoice\u{202E}gpj.exe",
            "dir/\u{2066}spoof.txt",
            "a//b.txt",
            "folder/",
        ];

        for case in invalid_cases {
            assert!(
                sanitize_rel_path(case).is_err(),
                "expected sanitize_rel_path to reject {case:?}"
            );
        }
    }

    #[test]
    fn test_is_allowed_lan_ip_and_incremental_frame_read() {
        for ok_ip in [
            "192.168.1.5",
            "10.0.0.42",
            "172.16.5.9",
            "169.254.12.34",
            "127.0.0.1",
            "::1",
            "fe80::1",
            "fd12:3456:789a::1",
        ] {
            let ip: IpAddr = ok_ip.parse().unwrap();
            assert!(is_allowed_lan_ip(ip), "expected allowed LAN IP: {ok_ip}");
        }

        for bad_ip in [
            "8.8.8.8",
            "1.1.1.1",
            "223.5.5.5",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "239.255.255.250",
            "::",
            "ff02::1",
            "2001:4860:4860::8888",
        ] {
            let ip: IpAddr = bad_ip.parse().unwrap();
            assert!(!is_allowed_lan_ip(ip), "expected rejected non-LAN IP: {bad_ip}");
        }

        // Oversized header claim with only 2 payload bytes must return UnexpectedEof without OOM.
        let mut fake_wire = Vec::new();
        fake_wire.push(MSG_OFFER);
        fake_wire.extend_from_slice(&(1_000_000u32).to_le_bytes());
        fake_wire.extend_from_slice(b"{}");
        let mut cursor = io::Cursor::new(fake_wire);
        let err = read_frame(&mut cursor, MAX_OFFER_FRAME_BYTES).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn test_unique_destination_path_renaming() {
        let dir = std::env::temp_dir().join(generate_unique_id("lb-proto-test"));
        fs::create_dir_all(&dir).expect("create temp dir");

        let base = dir.join("foo.txt");
        assert_eq!(unique_destination_path(&base), base);

        fs::write(&base, b"v0").unwrap();
        let first = unique_destination_path(&base);
        assert_eq!(first, dir.join("foo (1).txt"));

        fs::write(&first, b"v1").unwrap();
        let second = unique_destination_path(&base);
        assert_eq!(second, dir.join("foo (2).txt"));

        // File without extension
        let no_ext = dir.join("README");
        fs::write(&no_ext, b"r0").unwrap();
        assert_eq!(unique_destination_path(&no_ext), dir.join("README (1)"));

        // Dotfile
        let dotfile = dir.join(".gitignore");
        fs::write(&dotfile, b"d0").unwrap();
        assert_eq!(
            unique_destination_path(&dotfile),
            dir.join(".gitignore (1)")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
