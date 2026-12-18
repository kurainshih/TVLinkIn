//! 媒體通道封包（規格書 5.2）。
//!
//! 16 bytes 標頭，所有多位元組欄位皆為 big-endian（網路位元組序）：
//!
//! | offset | 長度 | 欄位 |
//! |---|---|---|
//! | 0 | 2 | Magic `0x4C43`（"LC"） |
//! | 2 | 1 | StreamType（0x01 影像、0x02 音訊） |
//! | 3 | 1 | Flags（bit0 關鍵幀、bit1 編碼設定 SPS/PPS） |
//! | 4 | 8 | Timestamp，微秒 PTS |
//! | 12 | 4 | PayloadLen |

pub const MAGIC: u16 = 0x4C43;
pub const HEADER_LEN: usize = 16;
/// 單一封包的最大負載（16 MiB），足以容納 4K 關鍵幀。
pub const MAX_PAYLOAD: u32 = 16 * 1024 * 1024;

pub const FLAG_KEYFRAME: u8 = 0b0000_0001;
pub const FLAG_CODEC_CONFIG: u8 = 0b0000_0010;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamType {
    Video = 0x01,
    Audio = 0x02,
}

impl TryFrom<u8> for StreamType {
    type Error = MediaHeaderError;
    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0x01 => Ok(Self::Video),
            0x02 => Ok(Self::Audio),
            other => Err(MediaHeaderError::UnknownStreamType(other)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaHeader {
    pub stream_type: StreamType,
    pub flags: u8,
    pub timestamp_us: u64,
    pub payload_len: u32,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum MediaHeaderError {
    #[error("bad magic 0x{0:04X}")]
    BadMagic(u16),
    #[error("unknown stream type 0x{0:02X}")]
    UnknownStreamType(u8),
    #[error("payload too large: {0} bytes")]
    PayloadTooLarge(u32),
}

impl MediaHeader {
    pub fn is_keyframe(&self) -> bool {
        self.flags & FLAG_KEYFRAME != 0
    }

    pub fn is_codec_config(&self) -> bool {
        self.flags & FLAG_CODEC_CONFIG != 0
    }

    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0..2].copy_from_slice(&MAGIC.to_be_bytes());
        b[2] = self.stream_type as u8;
        b[3] = self.flags;
        b[4..12].copy_from_slice(&self.timestamp_us.to_be_bytes());
        b[12..16].copy_from_slice(&self.payload_len.to_be_bytes());
        b
    }

    pub fn decode(b: &[u8; HEADER_LEN]) -> Result<Self, MediaHeaderError> {
        let magic = u16::from_be_bytes([b[0], b[1]]);
        if magic != MAGIC {
            return Err(MediaHeaderError::BadMagic(magic));
        }
        let payload_len = u32::from_be_bytes(b[12..16].try_into().unwrap());
        if payload_len > MAX_PAYLOAD {
            return Err(MediaHeaderError::PayloadTooLarge(payload_len));
        }
        Ok(Self {
            stream_type: StreamType::try_from(b[2])?,
            flags: b[3],
            timestamp_us: u64::from_be_bytes(b[4..12].try_into().unwrap()),
            payload_len,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_layout() {
        let h = MediaHeader {
            stream_type: StreamType::Video,
            flags: FLAG_KEYFRAME | FLAG_CODEC_CONFIG,
            timestamp_us: 0x0102_0304_0506_0708,
            payload_len: 0x00AB_CDEF,
        };
        let b = h.encode();
        assert_eq!(
            b,
            [b'L', b'C', 0x01, 0x03, 1, 2, 3, 4, 5, 6, 7, 8, 0x00, 0xAB, 0xCD, 0xEF]
        );
        let d = MediaHeader::decode(&b).unwrap();
        assert_eq!(d, h);
        assert!(d.is_keyframe() && d.is_codec_config());
    }

    #[test]
    fn rejects_bad_input() {
        let mut b = MediaHeader {
            stream_type: StreamType::Audio,
            flags: 0,
            timestamp_us: 0,
            payload_len: 4,
        }
        .encode();
        b[0] = 0;
        assert!(matches!(
            MediaHeader::decode(&b),
            Err(MediaHeaderError::BadMagic(_))
        ));
        b[0] = b'L';
        b[2] = 9;
        assert_eq!(
            MediaHeader::decode(&b),
            Err(MediaHeaderError::UnknownStreamType(9))
        );
        b[2] = 2;
        b[12..16].copy_from_slice(&(MAX_PAYLOAD + 1).to_be_bytes());
        assert!(matches!(
            MediaHeader::decode(&b),
            Err(MediaHeaderError::PayloadTooLarge(_))
        ));
    }
}
