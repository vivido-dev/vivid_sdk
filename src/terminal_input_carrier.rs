//! Private framed pipe shared by native applications using the PTY input helper.

// Rust guideline compliant 2026-10-07

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

/// Maximum bytes in a frame carrying legacy input or a terminal reply.
pub const LEGACY_CHUNK: usize = 4096;
const FRAME_LIMIT: usize = 65_536;

/// One frame on the private pipe to a PTY owner.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub enum Frame {
    /// Ordinary input queued before the local attachment.
    Legacy(Vec<u8>),
    /// A terminal-generated reply.
    Reply(Vec<u8>),
    /// A key transition and optional layout commit.
    Key {
        /// Physical keyboard-page usage.
        usage: u16,
        /// Normalized logical key.
        logical: String,
        /// Protocol key location.
        location: u8,
        /// Protocol modifier snapshot.
        modifiers: u8,
        /// Protocol key phase.
        phase: u8,
        /// Text produced by the keyboard layout.
        text: Option<String>,
        /// Original encoded terminal bytes.
        legacy: Vec<u8>,
    },
    /// One committed IME string.
    Text {
        /// Committed UTF-8 text.
        text: String,
        /// Original encoded terminal bytes.
        legacy: Vec<u8>,
    },
    /// A separate keyboard layout commit.
    Layout {
        /// Committed UTF-8 text.
        text: String,
        /// Encoded terminal bytes.
        legacy: Vec<u8>,
    },
    /// One complete paste.
    Paste {
        /// Committed UTF-8 text.
        text: String,
        /// Original encoded terminal bytes.
        legacy: Vec<u8>,
    },
    /// A gesture that exceeded the negotiated input bounds.
    OversizedGesture,
    /// Current eligibility of the originating terminal.
    Focus(bool),
    /// The originating terminal geometry.
    Size {
        /// Column count.
        columns: u16,
        /// Screen line count.
        lines: u16,
        /// Cell width in pixels.
        cell_width: u16,
        /// Cell height in pixels.
        cell_height: u16,
    },
}

impl Frame {
    /// Reads one frame, with a clean EOF at a frame boundary.
    ///
    /// # Errors
    ///
    /// Returns an error if framing, bounds, or I/O fails.
    pub fn read(source: &mut impl Read) -> io::Result<Option<Self>> {
        let mut header = [0; 4];
        match source.read_exact(&mut header[..1]) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(error) => return Err(error),
        }
        source.read_exact(&mut header[1..])?;
        let length = u32::from_be_bytes(header) as usize;
        if !(1..=FRAME_LIMIT).contains(&length) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid keyboard frame size",
            ));
        }
        let mut body = vec![0; length];
        source.read_exact(&mut body)?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid keyboard frame"))
    }

    /// Writes a frame on the SSH process pipe or the local relay socket.
    ///
    /// # Errors
    ///
    /// Returns an error if encoding, bounds, or I/O fails.
    pub fn write(&self, sink: &mut impl Write) -> io::Result<()> {
        let body = serde_json::to_vec(self).map_err(io::Error::other)?;
        let size = u32::try_from(body.len())
            .ok()
            .filter(|size| *size as usize <= FRAME_LIMIT)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "keyboard frame too large")
            })?;
        sink.write_all(&size.to_be_bytes())?;
        sink.write_all(&body)
    }
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyboardFrame").finish_non_exhaustive()
    }
}
