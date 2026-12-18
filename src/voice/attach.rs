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

    pub async fn receive(phone: &mut Option<Self>, stopping: bool) -> Option<frames::Input> {
        let Some(phone) = phone else {
            return std::future::pending().await;
        };
        if !stopping {
            return phone.input.recv().await;
        }
        // SSH can close stdin immediately after sending hangup. During
        // teardown EOF on input still leaves stdout open for the tail and
        // final state. A writer failure or a newer attachment ends that wait.
        tokio::select! {
            Some(input) = phone.input.recv() => Some(input),
            _ = phone.output.closed() => None,
        }
    }

    // A blocked phone must never stall agy audio. Let the phone reconnect
    // instead of accumulating seconds of audio to replay out of date.
    pub fn send(&self, frame: Vec<u8>) -> bool {
        self.output.try_send(frame).is_ok()
    }

    /// Forward one tail frame or finish at EOF. A control, heartbeat or
    /// replacement can cancel this at any await. Reserve space before taking
    /// audio so cancellation cannot lose a frame, and keep two slots free
    /// for state and pong. Missed audio is never replayed on reconnect.
    pub fn forward_tail<'a>(
        phone: Option<&Self>,
        audio: &'a mut mpsc::Receiver<Vec<u8>>,
    ) -> impl std::future::Future<Output = io::Result<bool>> + 'a {
        let output = phone.map(|phone| phone.output.clone());
        async move {
            let Some(output) = output else {
                return Ok(audio.recv().await.is_some());
            };
            let Ok(mut slots) = output.reserve_many(3).await else {
                // A failed phone writer is not speaker EOF. The phone event
                // loop will detach it, and a replacement may still arrive.
                return Ok(audio.recv().await.is_some());
            };
            if let Some(pcm) = audio.recv().await {
                if let Some(slot) = slots.next() {
                    slot.send(frames::encode(b'A', &pcm)?);
                }
                return Ok(true);
            }
            drop(slots);
            // The final state follows all accepted speaker frames. Keep the
            // wait for the writer interruptible under the same drain bound.
            let _ = output.reserve_many(output.max_capacity()).await;
            Ok(false)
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
