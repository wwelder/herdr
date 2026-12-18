//! Framing shared by the phone channel and the agy speaker stream.
use std::io;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};

const FRAME_LIMIT: usize = 1024 * 1024;
// 100 ms of 16 kHz mono s16le. Keep individual frames well below the
// 600 ms jitter budget so a frame never truncates itself.
pub(super) const MIC_LIMIT: usize = 3200;

pub(super) fn encode(kind: u8, body: &[u8]) -> io::Result<Vec<u8>> {
    check_size(body.len(), kind == b'M')?;
    let mut frame = Vec::with_capacity(5 + body.len());
    frame.push(kind);
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(body);
    Ok(frame)
}

pub(super) fn json(kind: u8, value: &impl Serialize) -> io::Result<Vec<u8>> {
    encode(kind, &serde_json::to_vec(value)?)
}

fn check_size(size: usize, mic: bool) -> io::Result<()> {
    if mic && (size == 0 || size > MIC_LIMIT || !size.is_multiple_of(2)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("M frame requires an even length of 2 to {MIC_LIMIT} bytes"),
        ));
    }
    if size > FRAME_LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized voice frame",
        ));
    }
    Ok(())
}

// Keep each reader in its own task. Cancelling read_exact halfway through a
// frame to service a ticker or another socket would lose the frame boundary.
pub(super) async fn read(
    stream: &mut (impl AsyncRead + Unpin),
    phone: bool,
) -> io::Result<(u8, Vec<u8>)> {
    let kind = stream.read_u8().await?;
    let len = stream.read_u32_le().await? as usize;
    // agy can send unrelated frame kinds on the speaker leg.
    check_size(len, phone && kind == b'M')?;
    let mut body = vec![0; len];
    stream.read_exact(&mut body).await?;
    Ok((kind, body))
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "lowercase")]
pub(super) enum Control {
    Hello { client: String },
    Mute,
    Unmute,
    Hangup,
    Ping { t: u64 },
}

#[derive(Debug, PartialEq)]
pub(super) enum Input {
    Mic(Vec<u8>),
    Control(Control),
    Rejected(String),
}

pub(super) async fn input(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Input> {
    let (kind, body) = read(stream, true).await?;
    match kind {
        b'M' => Ok(Input::Mic(body)),
        b'C' => serde_json::from_slice(&body)
            .map(Input::Control)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid voice control")),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unknown phone frame",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn phone_frames_and_control_json() {
        let mut bytes = encode(b'M', &[0x40; 640]).unwrap();
        assert_eq!(&bytes[..5], &[b'M', 0x80, 2, 0, 0]);
        let controls = [
            (
                r#"{"op":"hello","client":"herdrup/1"}"#,
                Control::Hello {
                    client: "herdrup/1".into(),
                },
            ),
            (r#"{"op":"mute"}"#, Control::Mute),
            (r#"{"op":"unmute"}"#, Control::Unmute),
            (r#"{"op":"hangup"}"#, Control::Hangup),
            (r#"{"op":"ping","t":42}"#, Control::Ping { t: 42 }),
        ];
        for (body, _) in &controls {
            bytes.extend(encode(b'C', body.as_bytes()).unwrap());
        }
        let mut reader = &bytes[..];
        assert_eq!(
            input(&mut reader).await.unwrap(),
            Input::Mic(vec![0x40; 640])
        );
        for (_, control) in controls {
            assert_eq!(input(&mut reader).await.unwrap(), Input::Control(control));
        }
        assert!(reader.is_empty());
    }

    #[tokio::test]
    async fn size_limits_checked_before_payload() {
        for bytes in [b"M\x01\x00\x01\x00", b"C\x01\x00\x10\x00"] {
            assert_eq!(
                input(&mut &bytes[..]).await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        for len in [0_u32, 3199, 3201, 3202, 65536] {
            let mut header = vec![b'M'];
            header.extend(len.to_le_bytes());
            let err = input(&mut header.as_slice()).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("3200 bytes"));
        }
        let mic = encode(b'M', &vec![0; MIC_LIMIT]).unwrap();
        assert!(matches!(input(&mut &mic[..]).await, Ok(Input::Mic(_))));
        assert!(input(&mut &b"M\x01\0\0\0"[..]).await.is_err());
        assert!(input(&mut &b"A\0\0\0\0"[..]).await.is_err());
        assert!(input(&mut &b"C\x01\0\0\0!"[..]).await.is_err());
        assert!(encode(b'A', &vec![0; FRAME_LIMIT + 1]).is_err());
    }

    #[tokio::test]
    async fn outbound_frames() {
        for kind in [b'A', b'S', b'P'] {
            let bytes = json(kind, &serde_json::json!({"t":42})).unwrap();
            assert_eq!(&bytes[..5], &[kind, 8, 0, 0, 0]);
            assert_eq!(
                read(&mut &bytes[..], false).await.unwrap(),
                (kind, br#"{"t":42}"#.to_vec())
            );
        }
    }
}
