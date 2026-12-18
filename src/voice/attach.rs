//! The SSH exec command is a byte pipe. Framing belongs to the call host.
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::{frames, read_status, voice_dir};

pub(crate) fn run(args: &[String]) -> io::Result<i32> {
    let dir = voice_dir()?;
    let call = match args {
        [option, id] if option == "--call" => id.clone(),
        [option] if option == "--active" => std::fs::read_to_string(dir.join("active.lock"))
            .unwrap_or_default()
            .trim()
            .to_owned(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: herdr voice-attach --call <id> | --active",
            ))
        }
    };
    if let Some(stream) = connect(&dir, &call) {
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

fn connect(dir: &Path, call: &str) -> Option<crate::ipc::LocalStream> {
    if read_status(dir, call).ok()?.state == "ended" {
        return None;
    }
    crate::ipc::connect_local_stream(&dir.join(format!("{call}.sock"))).ok()
}

/// Both halves are owned by this attachment. Replacing it cancels both
/// tasks and discards its input, even a partially received frame.
pub(super) struct Phone {
    input: mpsc::Receiver<frames::Input>,
    first: Option<frames::Input>,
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
            while let Ok(frame) = frames::input(&mut reader).await {
                if to_host.send(frame).await.is_err() {
                    break;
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
            first: None,
            output,
            tasks,
            reader,
        }
    }

    // voice.call.stop connects, immediately writes one hangup and closes.
    // Give that local write one mic tick to arrive before evicting a phone
    // that should receive the final state. The reader keeps partial frames.
    pub async fn stop_only(&mut self) -> bool {
        self.first = tokio::time::timeout(Duration::from_millis(20), self.input.recv())
            .await
            .ok()
            .flatten();
        matches!(
            self.first,
            Some(frames::Input::Control(frames::Control::Hangup))
        )
    }

    pub async fn receive(phone: &mut Option<Self>) -> Option<frames::Input> {
        let Some(phone) = phone else {
            return std::future::pending().await;
        };
        if let Some(first) = phone.first.take() {
            return Some(first);
        }
        phone.input.recv().await
    }

    // A blocked phone must never stall agy audio. Let the phone reconnect
    // instead of accumulating seconds of audio to replay out of date.
    pub fn send(&self, frame: Vec<u8>) -> bool {
        self.output.try_send(frame).is_ok()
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
