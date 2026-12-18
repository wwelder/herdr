//! Accept and run agy's independent connections without blocking the phone.
use super::pane::Pane;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{timeout_at, Instant};

use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::micwire::{self, Leg, Mic};
use super::state::State;

pub(super) struct VerifiedLeg {
    stream: TcpStream,
    leg: Leg,
    acknowledged: bool,
}

pub(super) struct Legs {
    pub pending: JoinSet<io::Result<VerifiedLeg>>,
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

    pub fn accept(&mut self, mut stream: TcpStream, pane: Arc<dyn Pane>, state: &State) {
        let mic_busy = state.mic_connected;
        let speaker_busy = state.speaker_rate.is_some();
        self.pending.spawn(async move {
            stream.set_nodelay(true)?;
            let peer = stream.peer_addr()?;
            let local = stream.local_addr()?;
            let deadline = Instant::now() + Duration::from_secs(1);
            let lookup = tokio::task::spawn_blocking(move || pane.verify_peer(peer, local));
            let leg = micwire::classify(&mut stream).await?;
            if matches!(leg, Leg::Mic) && mic_busy || matches!(leg, Leg::Speaker(_)) && speaker_busy
            {
                micwire::reject(&mut stream, "busy").await;
                return Err(io::Error::other("duplicate voice leg"));
            }

            // Keep agy's handshake clock independent of procfs/lsof. Until
            // verification succeeds, a mic has its own permanently empty queue
            // and speaker data stays in the socket.
            let acknowledged = matches!(leg, Leg::Speaker(_)) && !lookup.is_finished();
            if acknowledged {
                stream.write_all(micwire::OK).await?;
            }
            let silence = Mic::default();
            let verified = tokio::select! {
                result = timeout_at(deadline, lookup) => matches!(result, Ok(Ok(true))),
                result = silence.stream(&mut stream), if leg == Leg::Mic => {
                    result?;
                    false
                }
            };
            if !verified {
                micwire::reject(&mut stream, "unverified").await;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unverified voice peer",
                ));
            }
            Ok(VerifiedLeg {
                stream,
                leg,
                acknowledged,
            })
        });
    }

    pub async fn start(&mut self, state: &mut State, verified: VerifiedLeg) -> io::Result<()> {
        let VerifiedLeg {
            mut stream,
            leg,
            acknowledged,
        } = verified;
        match leg {
            Leg::Mic if !state.mic_connected => {
                let mic = self.mic.clone();
                self.running.spawn(async move { mic.stream(stream).await });
                state.mic_connected = true;
            }
            Leg::Speaker(rate) if state.speaker_rate.is_none() => {
                if !acknowledged {
                    stream.write_all(micwire::OK).await?;
                }
                state.speaker_rate = Some(rate);
                let speaker = self.speaker.clone();
                self.running.spawn(async move {
                    loop {
                        // A completed frame must never be held across an await:
                        // shutdown drains the channel after stopping this reader.
                        let Ok(slot) = speaker.reserve().await else {
                            return Ok(());
                        };
                        slot.send(micwire::audio(&mut stream).await?);
                    }
                });
            }
            _ => micwire::reject(&mut stream, "busy").await,
        }
        Ok(())
    }
}
