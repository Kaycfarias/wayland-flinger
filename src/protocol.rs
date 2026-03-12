/// Wire protocol for wayland-flinger.
///
/// All multi-byte integers are little-endian.
///
/// Message format:
///   [MessageHeader][payload bytes]
///
/// Frame payload is lz4-compressed ARGB8888 pixel data (row-major, no padding).

/// Magic bytes to identify the protocol
pub const MAGIC: [u8; 4] = *b"WFNG";

/// Protocol version
pub const VERSION: u32 = 1;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    /// Server → Client: a new surface was created
    SurfaceCreated = 1,
    /// Server → Client: a surface was destroyed
    SurfaceDestroyed = 2,
    /// Server → Client: a frame for a surface
    Frame = 3,
    /// Client → Server: pointer/touch/keyboard event
    Input = 4,
    /// Handshake: sent by server on connection
    Hello = 5,
    /// Client → Server: screen resolution (width u32 + height u32)
    Resolution = 6,
}

impl MessageType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::SurfaceCreated),
            2 => Some(Self::SurfaceDestroyed),
            3 => Some(Self::Frame),
            4 => Some(Self::Input),
            5 => Some(Self::Hello),
            6 => Some(Self::Resolution),
            _ => None,
        }
    }
}

/// Header for every message on the wire.
/// Total: 1 + 4 + 4 = 9 bytes.
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct MessageHeader {
    pub msg_type: u8,
    pub surface_id: u32,
    pub payload_len: u32,
}

impl MessageHeader {
    pub const SIZE: usize = 9;

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0] = self.msg_type;
        buf[1..5].copy_from_slice(&self.surface_id.to_le_bytes());
        buf[5..9].copy_from_slice(&self.payload_len.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8; Self::SIZE]) -> Self {
        Self {
            msg_type: buf[0],
            surface_id: u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]),
            payload_len: u32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]),
        }
    }
}

/// Frame metadata sent as part of Frame message payload (before compressed pixels).
/// Total: 4 + 4 + 4 + 1 = 13 bytes.
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct FrameHeader {
    pub width: u32,
    pub height: u32,
    /// Uncompressed size in bytes
    pub uncompressed_size: u32,
    /// Flags: bit 0 = delta frame (XOR with previous)
    pub flags: u8,
}

/// Frame flag: this frame is XOR-delta encoded against the previous frame.
pub const FRAME_FLAG_DELTA: u8 = 1;

impl FrameHeader {
    pub const SIZE: usize = 13;

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0..4].copy_from_slice(&self.width.to_le_bytes());
        buf[4..8].copy_from_slice(&self.height.to_le_bytes());
        buf[8..12].copy_from_slice(&self.uncompressed_size.to_le_bytes());
        buf[12] = self.flags;
        buf
    }
}

/// Hello message payload: magic + version.
/// Total: 4 + 4 = 8 bytes.
pub struct HelloPayload;

impl HelloPayload {
    pub fn to_bytes() -> [u8; 8] {
        let mut buf = [0u8; 8];
        buf[0..4].copy_from_slice(&MAGIC);
        buf[4..8].copy_from_slice(&VERSION.to_le_bytes());
        buf
    }
}

/// Touch event sub-types within an Input message.
pub const TOUCH_DOWN: u8 = 0;
pub const TOUCH_UP: u8 = 1;
pub const TOUCH_MOVE: u8 = 2;

/// SurfaceCreated payload: width + height (may be 0 if unknown yet).
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct SurfaceCreatedPayload {
    pub width: u32,
    pub height: u32,
}

impl SurfaceCreatedPayload {
    pub const SIZE: usize = 8;

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0..4].copy_from_slice(&self.width.to_le_bytes());
        buf[4..8].copy_from_slice(&self.height.to_le_bytes());
        buf
    }
}
