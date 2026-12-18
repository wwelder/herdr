//! Accept and run agy's independent connections without blocking the phone.
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::micwire::{self, Leg, Mic};
use super::pane::{Pane, PaneError};
use super::state::State;

pub(super) enum Admission {
    Verified(VerifiedLeg),
    Unavailable,
    End(PaneError),
}

pub(super) struct VerifiedLeg {
    stream: TcpStream,
    leg: Leg,
}

pub(super) struct Legs {
    pub pending: JoinSet<io::Result<Admission>>,
    pub running: JoinSet<io::Result<()>>,
    pub audio: mpsc::Receiver<Vec<u8>>,
    speaker: Option<mpsc::Sender<Vec<u8>>>,
    pub mic: Mic,
}

impl Legs {
    pub fn new() -> Self {
        let (speaker, audio) = mpsc::channel(4);
        Self {
            pending: JoinSet::new(),
            running: JoinSet::new(),
            mic: Mic::default(),
            speaker: Some(speaker),
            audio,
        }
    }

    pub fn accept(&mut self, mut stream: TcpStream, pane: Arc<dyn Pane>) {
        self.pending.spawn(async move {
            stream.set_nodelay(true)?;
            let peer = stream.peer_addr()?;
            let local = stream.local_addr()?;
            let owner = pane.clone();
            let lookup = tokio::task::spawn_blocking(move || owner.verify_peer(peer, local));
            // Classify concurrently with procfs/lsof. Neither an OK nor even
            // silence goes to a peer until both checks have succeeded.
            let (leg, verified) = tokio::join!(
                micwire::classify(&mut stream),
                timeout(Duration::from_secs(1), lookup)
            );
            if !matches!(verified, Ok(Ok(true))) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unverified voice peer",
                ));
            }
            let leg = leg?;
            // Verify terminal identity *after* the potentially slow peer lookup
            // and hello. Keep the socket here so shutdown can cancel admission.
            let check = tokio::task::spawn_blocking(move || pane.checked_snapshot()).await?;
            Ok(match check {
                Ok(Some(_)) => Admission::Verified(VerifiedLeg { stream, leg }),
                Ok(None) => Admission::Unavailable,
                Err(err) => Admission::End(err),
            })
        });
    }

    pub async fn start(&mut self, state: &mut State, verified: VerifiedLeg) -> io::Result<()> {
        let VerifiedLeg { mut stream, leg } = verified;
        match leg {
            Leg::Mic if !state.mic_connected => {
                let mic = self.mic.clone();
                self.running.spawn(async move { mic.stream(stream).await });
                state.mic_connected = true;
            }
            Leg::Speaker(rate) => {
                let Some(speaker) = self.speaker.take() else {
                    micwire::reject(&mut stream, "busy").await;
                    return Ok(());
                };
                if let Err(err) = stream.write_all(micwire::OK).await {
                    self.speaker = Some(speaker);
                    return Err(err);
                }
                state.speaker_rate = Some(rate);
                // The reader is the only sender. Receiver EOF therefore
                // follows every complete frame, even when the mic ends first.
                self.running.spawn(async move {
                    loop {
                        let bytes = micwire::audio(&mut stream).await?;
                        if speaker.send(bytes).await.is_err() {
                            return Ok(());
                        }
                    }
                });
            }
            Leg::Unsupported => micwire::reject(&mut stream, "unsupported").await,
            Leg::Mic => micwire::reject(&mut stream, "busy").await,
        }
        Ok(())
    }
}
