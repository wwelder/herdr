//! Server side of JETSKI-AUDIO/1. Only the speaker leg has framed payloads.
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{interval, timeout, MissedTickBehavior};

use super::frames;

const HELLO_WAIT: Duration = Duration::from_millis(200);
const TICK: Duration = Duration::from_millis(20);
const CHUNK: usize = 640;
const BUFFER: usize = 30 * CHUNK;
const _: () = assert!(frames::MIC_LIMIT <= BUFFER);
pub(super) const OK: &[u8] = b"\nJETSKI-AUDIO/1 OK\n";

#[derive(Debug, PartialEq)]
pub(super) enum Leg {
    Mic,
    Speaker(u32),
}

pub(super) async fn reject(stream: &mut (impl AsyncWrite + Unpin), reason: &str) {
    let _ = stream
        .write_all(format!("\nJETSKI-AUDIO/1 ERR {reason}\n").as_bytes())
        .await;
    let _ = stream.shutdown().await;
}

pub(super) async fn classify(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
) -> io::Result<Leg> {
    // Do not read beyond the LF. An incomplete hello is never a silent mic.
    let mut line = Vec::new();
    let result = timeout(HELLO_WAIT, async {
        while line.len() < 128 {
            let b = stream.read_u8().await?;
            if b == b'\n' {
                return Ok(true);
            }
            line.push(b);
        }
        Ok::<_, io::Error>(false)
    })
    .await;
    match result {
        Err(_) if line.is_empty() => return Ok(Leg::Mic),
        Ok(Err(err)) => return Err(err),
        Ok(Ok(true)) => {
            if let Some(rate) = line
                .strip_prefix(b"JETSKI-AUDIO/1 speaker rate=")
                .and_then(|n| std::str::from_utf8(n).ok())
                .and_then(|n| n.parse::<u32>().ok())
                .filter(|n| {
                    matches!(
                        n,
                        8000 | 16000 | 22050 | 24000 | 32000 | 44100 | 48000 | 96000
                    )
                })
            {
                return Ok(Leg::Speaker(rate));
            }
        }
        _ => {}
    }
    tracing::warn!(bytes = line.len(), "unsupported voice hello or rate");
    reject(stream, "unsupported").await;
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "unsupported voice hello",
    ))
}

pub(super) async fn audio(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    loop {
        let (kind, body) = frames::read(stream, false).await?;
        if kind == b'A' {
            return Ok(body);
        }
        tracing::warn!(kind, "ignored unknown speaker frame");
    }
}

/// A single 600 ms queue. Never hold its lock over an await or socket write.
#[derive(Clone, Default)]
pub(super) struct Mic(Arc<Mutex<VecDeque<u8>>>);

impl Mic {
    pub fn push(&self, bytes: &[u8]) {
        let mut queue = self.0.lock().expect("mic queue poisoned");
        let bytes = &bytes[bytes.len().saturating_sub(BUFFER)..];
        let drop_len = (queue.len() + bytes.len()).saturating_sub(BUFFER);
        queue.drain(..drop_len);
        queue.extend(bytes);
    }

    pub fn clear(&self) {
        self.0.lock().expect("mic queue poisoned").clear();
    }

    pub(super) fn next(&self) -> [u8; CHUNK] {
        let mut chunk = [0; CHUNK];
        let mut queue = self.0.lock().expect("mic queue poisoned");
        let count = queue.len().min(CHUNK);
        for (out, sample) in chunk.iter_mut().zip(queue.drain(..count)) {
            *out = sample;
        }
        chunk
    }

    pub async fn stream(&self, mut stream: impl AsyncRead + AsyncWrite + Unpin) -> io::Result<()> {
        let mut ticks = interval(TICK);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticks.tick() => stream.write_all(&self.next()).await?,
                // agy sends nothing on this socket. Notice FIN immediately.
                result = stream.read_u8() => {
                    result?;
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected mic input"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn captured_speaker_exchange() {
        let (mut agy, mut host) = duplex(1024);
        agy.write_all(b"JETSKI-AUDIO/1 speaker rate=24000\n")
            .await
            .unwrap();
        assert_eq!(classify(&mut host).await.unwrap(), Leg::Speaker(24000));
        host.write_all(OK).await.unwrap();
        let mut reply = [0; 19];
        agy.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"\nJETSKI-AUDIO/1 OK\n");
        // mitm2.log, frames 1, 2 and 100. Exercise split headers and bodies.
        for (header, size) in [
            ([0x41, 0x02, 0x4b, 0, 0], 19202),
            ([0x41, 0x00, 0x21, 0, 0], 8448),
            ([0x41, 0xc0, 0x21, 0, 0], 8640),
        ] {
            let body = vec![0x35; size];
            let ((), received) = tokio::join!(
                async {
                    agy.write_all(b"X\x01\0\0\0?").await.unwrap();
                    agy.write_all(&header[..2]).await.unwrap();
                    agy.write_all(&header[2..]).await.unwrap();
                    agy.write_all(&body).await.unwrap();
                },
                audio(&mut host)
            );
            assert_eq!(received.unwrap(), body);
        }
        assert_eq!(
            audio(&mut &b"A\x01\0\x10\0"[..]).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn unknown_rate_line_or_incomplete_hello_is_not_a_mic() {
        for hello in ["JETSKI-AUDIO/1 speaker rate=0\n", "other\n", "JETSKI"] {
            let (mut agy, mut host) = duplex(128);
            agy.write_all(hello.as_bytes()).await.unwrap();
            assert!(classify(&mut host).await.is_err());
            let mut reply = Vec::new();
            agy.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, b"\nJETSKI-AUDIO/1 ERR unsupported\n");
        }
    }

    #[tokio::test]
    async fn silence_identifies_the_mic() {
        let (_agy, mut host) = duplex(128);
        assert_eq!(classify(&mut host).await.unwrap(), Leg::Mic);
    }

    #[test]
    fn maximum_mic_frames_fit_whole_and_overflow_sheds_the_oldest() {
        let mic = Mic::default();
        for n in 1..=7 {
            mic.push(&[n; frames::MIC_LIMIT]);
        }
        for n in 2..=7 {
            for _ in 0..5 {
                assert_eq!(mic.next(), [n; CHUNK]);
            }
        }
        assert_eq!(mic.next(), [0; CHUNK]);
    }

    #[test]
    fn jitter_buffer_keeps_newest_600ms_and_zero_fills() {
        let mic = Mic::default();
        mic.push(&[3; CHUNK]);
        mic.push(&[4; BUFFER - 2]);
        let first = mic.next();
        assert_eq!(&first[..4], &[3, 3, 4, 4]);
        mic.push(&[6; BUFFER + CHUNK]);
        for _ in 0..30 {
            assert_eq!(mic.next(), [6; CHUNK]);
        }
        mic.push(&[1, 2]);
        assert_eq!(&mic.next()[..4], &[1, 2, 0, 0]);
        mic.push(&[3; CHUNK]);
        mic.clear();
        assert_eq!(mic.next(), [0; CHUNK]);
    }
}
