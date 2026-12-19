//! WebSocket 帧编解码：只做帧级解析与重帧。
//!
//! 透传时保留线缆上的原始字节（`raw_header` + `raw_payload`），掩码与扩展位
//! 原样保留；只有在断点编辑时才重帧并重新掩码。

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 单条 WebSocket 帧的解析结果。
#[derive(Debug, Clone)]
pub struct Frame {
    /// 是否为消息最后一帧（FIN）。
    pub fin: bool,
    /// RFC 6455 opcode：0=continuation 1=text 2=binary 8=close 9=ping 10=pong。
    pub opcode: u8,
    /// 是否带掩码（客户端→服务端必须为 true）。
    pub masked: bool,
    /// 未掩码的负载（抓取 / 编辑用）。
    pub payload: Vec<u8>,
    /// 线缆上的原始帧头（2–14 字节，含扩展长度与掩码键），透传时原样写回。
    pub raw_header: Vec<u8>,
    /// 线缆上的原始负载字节（掩码态），透传时原样写回；未掩码帧为空，直接写 `payload`。
    pub raw_payload: Vec<u8>,
}

impl Frame {
    /// 是否为控制帧（ping/pong/close），控制帧不可分片、负载 ≤ 125。
    pub fn is_control(&self) -> bool {
        self.opcode & 0x08 != 0
    }

    /// 是否为数据帧（text/binary/continuation）。
    pub fn is_data(&self) -> bool {
        matches!(self.opcode, 0x0..=0x2)
    }
}

/// 读取一条帧。`max_payload` 限制单帧负载，超出返回 `InvalidData`。
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_payload: u64,
) -> std::io::Result<Frame> {
    let mut header = vec![0u8; 2];
    reader.read_exact(&mut header).await?;
    let b0 = header[0];
    let b1 = header[1];
    let fin = b0 & 0x80 != 0;
    let opcode = b0 & 0x0f;
    let masked = b1 & 0x80 != 0;
    let mut len: u64 = (b1 & 0x7f) as u64;

    if len == 126 {
        let mut ext = [0u8; 2];
        reader.read_exact(&mut ext).await?;
        header.extend_from_slice(&ext);
        len = u16::from_be_bytes(ext) as u64;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        reader.read_exact(&mut ext).await?;
        header.extend_from_slice(&ext);
        len = u64::from_be_bytes(ext);
    }

    if len > max_payload {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("WebSocket 帧负载 {len} 超过上限 {max_payload}"),
        ));
    }

    let mut mask_key = [0u8; 4];
    if masked {
        reader.read_exact(&mut mask_key).await?;
        header.extend_from_slice(&mask_key);
    }

    let mut raw_payload = vec![0u8; len as usize];
    reader.read_exact(&mut raw_payload).await?;

    let payload = if masked {
        // 掩码帧：解码出 payload，raw_payload 保留线缆字节供透传。
        raw_payload
            .iter()
            .enumerate()
            .map(|(i, byte)| byte ^ mask_key[i & 3])
            .collect()
    } else {
        // 未掩码帧：payload 即线缆字节，raw_payload 置空，避免双份拷贝。
        std::mem::take(&mut raw_payload)
    };

    Ok(Frame {
        fin,
        opcode,
        masked,
        payload,
        raw_header: header,
        raw_payload,
    })
}

/// 原样写回（透传）：帧头 + 线缆负载，字节级一致。
/// 掩码帧写原始字节，未掩码帧直接写 `payload`（两者内容相同）。
pub async fn write_frame_raw<W: AsyncWrite + Unpin>(
    writer: &mut W,
    frame: &Frame,
) -> std::io::Result<()> {
    writer.write_all(&frame.raw_header).await?;
    if frame.masked {
        writer.write_all(&frame.raw_payload).await?;
    } else {
        writer.write_all(&frame.payload).await?;
    }
    Ok(())
}

/// 重帧（编辑后）：按 opcode/fin/masked 重新序列化，`masked` 为真时用随机键掩码。
pub fn frame_bytes(opcode: u8, fin: bool, masked: bool, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push((if fin { 0x80 } else { 0x00 }) | (opcode & 0x0f));
    let len = payload.len() as u64;
    let mask_bit = if masked { 0x80 } else { 0x00 };
    if len < 126 {
        out.push(mask_bit | len as u8);
    } else if len <= u16::MAX as u64 {
        out.push(mask_bit | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(mask_bit | 127);
        out.extend_from_slice(&len.to_be_bytes());
    }
    if masked {
        let key = uuid::Uuid::new_v4();
        let key = &key.as_bytes()[..4];
        out.extend_from_slice(key);
        for (i, byte) in payload.iter().enumerate() {
            out.push(byte ^ key[i & 3]);
        }
    } else {
        out.extend_from_slice(payload);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn round_trip_masked_client_frame() {
        let (mut writer, mut reader) = tokio::io::duplex(64);
        let bytes = frame_bytes(0x1, true, true, b"hello");
        writer.write_all(&bytes).await.unwrap();

        let frame = read_frame(&mut reader, 1024).await.unwrap();
        assert_eq!(frame.opcode, 0x1);
        assert!(frame.fin);
        assert!(frame.masked);
        assert_eq!(frame.payload, b"hello");
        // 透传字节与原始字节一致。
        assert_eq!(frame.raw_header, bytes[..frame.raw_header.len()]);
        assert_eq!(frame.raw_payload, bytes[frame.raw_header.len()..]);
    }

    #[tokio::test]
    async fn round_trip_unmasked_server_frame() {
        let bytes = frame_bytes(0x2, true, false, b"world");
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&bytes).await.unwrap();

        let frame = read_frame(&mut reader, 1024).await.unwrap();
        assert_eq!(frame.opcode, 0x2);
        assert!(!frame.masked);
        assert_eq!(frame.payload, b"world");
        // 未掩码帧不再保留第二份负载拷贝。
        assert!(frame.raw_payload.is_empty());
    }

    #[tokio::test]
    async fn write_frame_raw_uses_payload_for_unmasked_frames() {
        let bytes = frame_bytes(0x2, true, false, b"world");
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&bytes).await.unwrap();
        let frame = read_frame(&mut reader, 1024).await.unwrap();

        let mut out = Vec::new();
        write_frame_raw(&mut out, &frame).await.unwrap();
        assert_eq!(out, bytes, "透传字节应与线缆字节一致");
    }

    #[tokio::test]
    async fn reads_extended_lengths() {
        // 126 与 127 扩展长度路径。
        for len in [125u64, 126, 65535, 65536] {
            let payload = vec![b'x'; len as usize];
            let bytes = frame_bytes(0x1, true, false, &payload);
            let (mut writer, mut reader) = tokio::io::duplex(len as usize + 32);
            writer.write_all(&bytes).await.unwrap();
            let frame = read_frame(&mut reader, len + 1).await.unwrap();
            assert_eq!(frame.payload.len(), len as usize);
        }
    }

    #[tokio::test]
    async fn rejects_oversized_payload() {
        let bytes = frame_bytes(0x1, true, false, b"toolong");
        let (mut writer, mut reader) = tokio::io::duplex(64);
        writer.write_all(&bytes).await.unwrap();
        let err = read_frame(&mut reader, 3).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
