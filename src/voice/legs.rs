//! Accept and run agy's independent connections without blocking the phone.
use std::io;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::micwire::{self, Leg, Mic};
use super::state::State;

pub(super) struct Legs {
    pub pending: JoinSet<io::Result<(TcpStream, Leg)>>,
    pub running: JoinSet<io::Result<()>>,
    pub audio: mpsc::Receiver<Vec<u8>>,
    speaker: mpsc::Sender<Vec<u8>>,
    pub mic: Mic,
}

impl Legs {
    pub fn new() -> Self {
        let (speaker, audio) = mpsc::channel(4);
        Self {
            pending: JoinSet::new(),
            running: JoinSet::new(),
            mic: Mic::default(),
            speaker,
            audio,
        }
    }

    pub fn accept(&mut self, mut stream: TcpStream, shell_pid: Option<u32>) {
        self.pending.spawn(async move {
            stream.set_nodelay(true)?;
            let peer = stream.peer_addr()?;
            let local = stream.local_addr()?;
            // Bound the lookup and overlap it with the 200 ms first-line wait.
            let lookup = tokio::task::spawn_blocking(move || {
                crate::platform::voice_peer_in_pane(peer, local, shell_pid?)
            });
            let (classification, lookup) = tokio::join!(
                micwire::classify(&mut stream),
                tokio::time::timeout(Duration::from_millis(190), lookup)
            );
            let leg = classification?;
            match lookup {
                Ok(Ok(Some(false))) => {
                    micwire::reject(&mut stream, "foreign").await;
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "foreign voice peer",
                    ));
                }
                Ok(Ok(Some(true))) => {}
                _ => tracing::warn!(%peer, "voice peer pid or ancestry unavailable"),
            }
            Ok((stream, leg))
        });
    }

    pub async fn start(
        &mut self,
        state: &mut State,
        mut stream: TcpStream,
        leg: Leg,
    ) -> io::Result<()> {
        match leg {
            Leg::Mic if !state.mic_connected => {
                let mic = self.mic.clone();
                self.running.spawn(async move { mic.stream(stream).await });
                state.mic_connected = true;
            }
            Leg::Speaker(rate) if state.speaker_rate.is_none() => {
                stream.write_all(micwire::OK).await?;
                state.speaker_rate = Some(rate);
                let speaker = self.speaker.clone();
                self.running.spawn(async move {
                    loop {
                        let audio = micwire::audio(&mut stream).await?;
                        if speaker.send(audio).await.is_err() {
                            return Ok(());
                        }
                    }
                });
            }
            _ => micwire::reject(&mut stream, "busy").await,
        }
        Ok(())
    }
}
