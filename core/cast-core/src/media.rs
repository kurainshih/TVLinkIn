//! 媒體通道封包讀寫（規格書 5.2；Phase 2 鏡像使用）。

use cast_protocol::media::{MediaHeader, MediaHeaderError, StreamType, HEADER_LEN};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Header(#[from] MediaHeaderError),
    #[error("payload too large: {0} bytes")]
    PayloadTooLarge(usize),
}

/// 一個完整的影音封包。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPacket {
    pub stream_type: StreamType,
    pub flags: u8,
    pub timestamp_us: u64,
    pub payload: Vec<u8>,
}

impl MediaPacket {
    pub fn header(&self) -> Result<MediaHeader, MediaError> {
        let len = u32::try_from(self.payload.len())
            .ok()
            .filter(|l| *l <= cast_protocol::media::MAX_PAYLOAD)
            .ok_or(MediaError::PayloadTooLarge(self.payload.len()))?;
        Ok(MediaHeader {
            stream_type: self.stream_type,
            flags: self.flags,
            timestamp_us: self.timestamp_us,
            payload_len: len,
        })
    }
}

/// 寫出一個封包（標頭 + 負載）。
pub async fn write_packet<W: AsyncWrite + Unpin>(
    w: &mut W,
    packet: &MediaPacket,
) -> Result<(), MediaError> {
    let header = packet.header()?.encode();
    w.write_all(&header).await?;
    w.write_all(&packet.payload).await?;
    Ok(())
}

/// 讀取一個封包。
pub async fn read_packet<R: AsyncRead + Unpin>(r: &mut R) -> Result<MediaPacket, MediaError> {
    let mut header = [0u8; HEADER_LEN];
    r.read_exact(&mut header).await?;
    let header = MediaHeader::decode(&header)?;
    let mut payload = vec![0u8; header.payload_len as usize];
    r.read_exact(&mut payload).await?;
    Ok(MediaPacket {
        stream_type: header.stream_type,
        flags: header.flags,
        timestamp_us: header.timestamp_us,
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cast_protocol::media::FLAG_KEYFRAME;

    #[tokio::test]
    async fn packet_roundtrip_over_stream() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let packets = vec![
            MediaPacket {
                stream_type: StreamType::Video,
                flags: FLAG_KEYFRAME,
                timestamp_us: 33_333,
                payload: vec![0, 0, 0, 1, 0x65, 1, 2, 3],
            },
            MediaPacket {
                stream_type: StreamType::Audio,
                flags: 0,
                timestamp_us: 40_000,
                payload: vec![9; 300],
            },
        ];
        let sent = packets.clone();
        let writer = tokio::spawn(async move {
            for p in &sent {
                write_packet(&mut a, p).await.unwrap();
            }
        });
        for p in &packets {
            assert_eq!(&read_packet(&mut b).await.unwrap(), p);
        }
        writer.await.unwrap();
    }
}
