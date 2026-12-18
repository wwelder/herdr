//! The SSH exec command is a byte pipe. Framing belongs to the call host.
use std::io::{self, Write};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::{frames, locked_call, validate_id, voice_dir};

pub(crate) fn run(args: &[String]) -> io::Result<i32> {
    let call = match args {
        [option, id] if option == "--call" => id.clone(),
        [option] if option == "--active" => locked_call(&voice_dir()?)?.unwrap_or_default(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: herdr voice-attach --call <id> | --active",
            ))
        }
    };
    if let Some(stream) = connect(&call) {
        crate::platform::forward_remote_bridge_stdio(stream, false)?;
        return Ok(0);
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(&frames::json(
        b'S',
        &serde_json::json!({
            "v": 1, "call_id": call, "state": "ended", "reason": "no_such_call"
        }),
    )?)?;
    stdout.flush()?;
    Ok(2)
}

fn connect(call: &str) -> Option<crate::ipc::LocalStream> {
    validate_id(call).ok()?;
    let path = crate::platform::voice_socket_path(call, false).ok()?;
    crate::ipc::connect_local_stream(&path).ok()
}

/// Both halves are owned by this attachment. Replacing it cancels both
/// tasks and discards its input, even a partially received frame.
pub(super) struct Phone {
    input: mpsc::Receiver<frames::Input>,
    output: mpsc::Sender<Vec<u8>>,
    tasks: JoinSet<()>,
    reader: tokio::task::AbortHandle,
}

impl Phone {
    pub fn new(stream: UnixStream) -> Self {
        let (mut reader, mut writer) = stream.into_split();
        let (to_host, input) = mpsc::channel(4);
        let (output, mut from_host) = mpsc::channel::<Vec<u8>>(8);
        let mut tasks = JoinSet::new();
        let reader = tasks.spawn(async move {
            loop {
                match frames::input(&mut reader).await {
                    Ok(frame) => {
                        if to_host.send(frame).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        if err.kind() == io::ErrorKind::InvalidData {
                            let _ = to_host.send(frames::Input::Rejected(err.to_string())).await;
                        }
                        break;
                    }
                }
            }
        });
        tasks.spawn(async move {
            while let Some(frame) = from_host.recv().await {
                if writer.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });
        Self {
            input,
            output,
            tasks,
            reader,
        }
    }

    pub async fn receive(phone: &mut Option<Self>) -> Option<frames::Input> {
        let Some(phone) = phone else {
            return std::future::pending().await;
        };
        phone.input.recv().await
    }

    // A blocked phone must never stall agy audio. Let the phone reconnect
    // instead of accumulating seconds of audio to replay out of date.
    pub fn send(&self, frame: Vec<u8>) -> bool {
        self.output.try_send(frame).is_ok()
    }

    /// Wait for the reader to reach EOF while the phone consumes its tail.
    /// The host bounds this wait and continues to listen for API hangups.
    pub async fn drain(&mut self, audio: &mut mpsc::Receiver<Vec<u8>>) -> bool {
        tokio::select! {
            hangup = async {
                while let Some(input) = self.input.recv().await {
                    if matches!(input, frames::Input::Control(frames::Control::Hangup)) {
                        return true;
                    }
                }
                false
            } => hangup,
            _ = async {
                while let Some(pcm) = audio.recv().await {
                    let Ok(bytes) = frames::encode(b'A', &pcm) else { break };
                    if self.output.send(bytes).await.is_err() { break; }
                }
                // Stay in the interruptible drain until the writer has
                // picked up the whole queue, including the last audio frame.
                let _ = self.output.reserve_many(self.output.max_capacity()).await;
            } => false,
        }
    }

    pub async fn finish(self, frame: Vec<u8>) {
        let Self {
            output,
            mut tasks,
            reader,
            ..
        } = self;
        reader.abort();
        let _ = tokio::time::timeout(Duration::from_millis(200), async {
            let _ = output.send(frame).await;
            drop(output);
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
}
