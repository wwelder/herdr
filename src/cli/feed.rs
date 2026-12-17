use std::io::Read;
use std::time::{Duration, Instant};

use crate::api::schema::{
    FeedAskImagesParams, FeedAskParams, FeedAskWaitParams, FeedFollowupParams, FeedImageUpload,
    FeedOrderParams, FeedPostParams, FeedReceiptParams, FeedReceiptStatus, FeedRecoverParams,
    FeedReopenParams, FeedReplyParams, FeedThreadParams, FeedTraceParams, Method, Request,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const USAGE: &str = "usage: herdr feed ask [--source NAME] [--image PATH]... [--wait [--timeout SECONDS]] < card.json
       herdr feed done SOURCE/ID --answer TOKEN --text RESULT [--failed] [--by NAME] [--local]
       herdr feed recover SOURCE/ID --answer TOKEN [--local]
       herdr feed reply SOURCE/ID [--generation GENERATION] | herdr feed pending
       herdr feed trace SOURCE/ID --kind KIND --text TEXT|- [--by NAME] [--at RFC3339]
             [--answer TOKEN | --generation GENERATION] [--meta KEY=VALUE]... [--key KEY] [--local]
       herdr feed thread SOURCE/ID [--local]
       herdr feed reopen SOURCE/ID [--by NAME] [--why TEXT] [--wait] [--timeout SECONDS] < card.json
       herdr feed post SOURCE [--id ID] [--by NAME] < card.json
       herdr feed order SOURCE ID...
       herdr feed followup SOURCE/ID --text TEXT|- [--generation GENERATION]";

pub(super) fn run_feed_command(args: &[String]) -> std::io::Result<i32> {
    match args {
        [pending] if pending == "pending" => {
            println!(
                "{}",
                crate::api::feed::pending_count(
                    &crate::api::feed::feeds_dir(),
                    OffsetDateTime::now_utc(),
                )
            );
            Ok(0)
        }
        [done, reference, flags @ ..] if done == "done" => {
            let Some((answer, status, text, by, local)) = done_args(flags) else {
                return Ok(usage());
            };
            let by = by.map(str::to_owned).unwrap_or_else(default_by);
            if !local {
                return super::print_response(&request(Method::FeedReceipt(FeedReceiptParams {
                    card: reference.clone(),
                    answer: answer.to_owned(),
                    status,
                    text: text.to_owned(),
                    by,
                }))?);
            }
            match crate::api::feed::record_receipt(
                &crate::api::feed::feeds_dir(),
                reference,
                answer,
                status,
                text,
                &by,
                OffsetDateTime::now_utc(),
            ) {
                Ok(receipt) => {
                    println!(
                        "{}",
                        json!({"result": {"type": "feed_receipt", "card": reference, "answer": answer, "receipt": receipt}})
                    );
                    Ok(0)
                }
                Err(error) => {
                    eprintln!("{}", json!({"error": error}));
                    Ok(1)
                }
            }
        }
        [recover, reference, flags @ ..] if recover == "recover" => {
            let Some((answer, local)) = recover_args(flags) else {
                return Ok(usage());
            };
            let params = FeedRecoverParams {
                card: reference.clone(),
                answer: answer.to_owned(),
            };
            if !local {
                return super::print_response(&request(Method::FeedRecover(params))?);
            }
            match crate::api::feed::recover_wake(
                &crate::api::feed::feeds_dir(),
                &params,
                OffsetDateTime::now_utc(),
            ) {
                Ok((wake, output)) => {
                    println!(
                        "{}",
                        json!({"result": {"type": "feed_recovered", "card": reference, "answer": answer, "wake": wake, "output": output}})
                    );
                    Ok(0)
                }
                Err(error) => {
                    eprintln!("{}", json!({"error": error}));
                    Ok(1)
                }
            }
        }
        [reply, reference, flags @ ..] if reply == "reply" => {
            let Some((source, id)) = reference.split_once('/') else {
                return Ok(usage());
            };
            let generation = match flags {
                [] => None,
                [flag, generation] if flag == "--generation" => Some(generation.clone()),
                _ => return Ok(usage()),
            };
            super::print_response(&request(Method::FeedReply(FeedReplyParams {
                source: source.into(),
                id: id.into(),
                generation,
            }))?)
        }
        [ask, flags @ ..] if ask == "ask" => ask_command(flags),
        [trace, reference, flags @ ..] if trace == "trace" => trace_command(reference, flags),
        [thread, reference, flags @ ..] if thread == "thread" => {
            let local = match flags {
                [] => false,
                [flag] if flag == "--local" => true,
                _ => return Ok(usage()),
            };
            let Some((source, id)) = reference.split_once('/') else {
                return Ok(usage());
            };
            if !local {
                return super::print_response(&request(Method::FeedThread(FeedThreadParams {
                    source: source.to_owned(),
                    id: id.to_owned(),
                }))?);
            }
            local_result(
                crate::api::feed::thread_of(
                    &crate::api::feed::feeds_dir(),
                    source,
                    id,
                    OffsetDateTime::now_utc(),
                )
                .map(|thread| json!({"type": "feed_thread", "thread": thread})),
            )
        }
        [reopen, reference, flags @ ..] if reopen == "reopen" => reopen_command(reference, flags),
        [followup, reference, flags @ ..] if followup == "followup" => {
            let (Some((text, generation)), Some((source, id))) =
                (followup_args(flags), reference.split_once('/'))
            else {
                return Ok(usage());
            };
            let text = match text.as_str() {
                "-" => match read_stdin(8 * 1024)? {
                    Some(text) => text,
                    None => return Ok(2),
                },
                _ => text,
            };
            super::print_response(&request(Method::FeedFollowup(FeedFollowupParams {
                source: source.to_owned(),
                id: id.to_owned(),
                text,
                generation,
            }))?)
        }
        [post, source, flags @ ..] if post == "post" => {
            let Some((id, by)) = post_args(flags) else {
                return Ok(usage());
            };
            let Some(card) = read_card()? else {
                return Ok(usage());
            };
            super::print_response(&request(Method::FeedPost(FeedPostParams {
                source: source.clone(),
                id,
                card,
                by: Some(by.unwrap_or_else(default_by)),
            }))?)
        }
        [order, source, ids @ ..] if order == "order" => {
            super::print_response(&request(Method::FeedOrder(FeedOrderParams {
                source: source.clone(),
                order: ids.to_vec(),
            }))?)
        }
        _ => Ok(usage()),
    }
}

/// Who the step or card is by when `--by` does not say: the user running the command.
fn default_by() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|user| !user.trim().is_empty())
        .unwrap_or_else(|| "local asker".to_owned())
}

/// Prints a local call's result as the server would, or its error.
fn local_result(result: Result<Value, crate::api::schema::ErrorBody>) -> std::io::Result<i32> {
    match result {
        Ok(result) => {
            println!("{}", json!({ "result": result }));
            Ok(0)
        }
        Err(error) => {
            eprintln!("{}", json!({ "error": error }));
            Ok(1)
        }
    }
}

/// Up to `limit` bytes of stdin; None (after saying why) when there is more, so nothing is
/// sent cut short.
fn read_stdin(limit: u64) -> std::io::Result<Option<String>> {
    let mut text = String::new();
    std::io::stdin().take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        eprintln!("stdin holds more than {limit} bytes");
        return Ok(None);
    }
    Ok(Some(text))
}

/// `--text TEXT|-` and `--generation GENERATION` of `herdr feed followup`.
fn followup_args(mut flags: &[String]) -> Option<(String, Option<String>)> {
    let (mut text, mut generation) = (None, None);
    while let [flag, rest @ ..] = flags {
        match (flag.as_str(), rest) {
            ("--text", [value, next @ ..]) if text.is_none() => {
                text = Some(value.clone());
                flags = next;
            }
            ("--generation", [value, next @ ..]) if generation.is_none() => {
                generation = Some(value.clone());
                flags = next;
            }
            _ => return None,
        }
    }
    Some((text?, generation))
}

/// The card on stdin, as JSON; None (after saying why) when it is not.
fn read_card() -> std::io::Result<Option<Value>> {
    let mut text = String::new();
    std::io::stdin()
        .take(256 * 1024 + 1)
        .read_to_string(&mut text)?;
    match serde_json::from_str(&text) {
        Ok(card) => Ok(Some(card)),
        Err(parse) => {
            eprintln!("the card on stdin is not JSON: {parse}");
            Ok(None)
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct TraceArgs {
    kind: Option<String>,
    text: Option<String>,
    by: Option<String>,
    at: Option<String>,
    answer: Option<String>,
    generation: Option<String>,
    meta: BTreeMap<String, String>,
    key: Option<String>,
    local: bool,
}

fn trace_args(mut flags: &[String]) -> Option<TraceArgs> {
    let mut args = TraceArgs::default();
    while let [flag, rest @ ..] = flags {
        let set = |slot: &mut Option<String>, value: &String| {
            slot.is_none().then(|| *slot = Some(value.clone()))
        };
        match (flag.as_str(), rest) {
            ("--kind", [value, next @ ..]) => {
                set(&mut args.kind, value)?;
                flags = next;
            }
            ("--text", [value, next @ ..]) => {
                set(&mut args.text, value)?;
                flags = next;
            }
            ("--by", [value, next @ ..]) => {
                set(&mut args.by, value)?;
                flags = next;
            }
            ("--at", [value, next @ ..]) => {
                set(&mut args.at, value)?;
                flags = next;
            }
            ("--answer", [value, next @ ..]) if args.generation.is_none() => {
                set(&mut args.answer, value)?;
                flags = next;
            }
            ("--generation", [value, next @ ..]) if args.answer.is_none() => {
                set(&mut args.generation, value)?;
                flags = next;
            }
            ("--key", [value, next @ ..]) => {
                set(&mut args.key, value)?;
                flags = next;
            }
            ("--meta", [pair, next @ ..]) => {
                let (key, value) = pair.split_once('=')?;
                if args.meta.insert(key.to_owned(), value.to_owned()).is_some() {
                    return None;
                }
                flags = next;
            }
            ("--local", _) if !args.local => {
                args.local = true;
                flags = rest;
            }
            _ => return None,
        }
    }
    (args.kind.is_some() && args.text.is_some()).then_some(args)
}

fn trace_command(reference: &str, flags: &[String]) -> std::io::Result<i32> {
    let Some(args) = trace_args(flags) else {
        return Ok(usage());
    };
    let text = match args.text.as_deref() {
        Some("-") => match read_stdin(8 * 1024)? {
            Some(text) => text,
            None => return Ok(2),
        },
        Some(text) => text.to_owned(),
        None => return Ok(usage()),
    };
    let params = FeedTraceParams {
        card: reference.to_owned(),
        kind: args.kind.unwrap_or_default(),
        text,
        by: args.by.unwrap_or_else(default_by),
        at: args.at,
        generation: args.generation,
        answer: args.answer,
        meta: args.meta,
        key: args.key,
    };
    if !args.local {
        return super::print_response(&request(Method::FeedTrace(params))?);
    }
    local_result(
        crate::api::feed::trace_step(
            &crate::api::feed::feeds_dir(),
            &params,
            OffsetDateTime::now_utc(),
        )
        .map(|(event, duplicate)| {
            json!({"type": "feed_traced", "event": event, "duplicate": duplicate})
        }),
    )
}

fn post_args(mut flags: &[String]) -> Option<(Option<String>, Option<String>)> {
    let (mut id, mut by) = (None, None);
    while let [flag, rest @ ..] = flags {
        match (flag.as_str(), rest) {
            ("--id", [value, next @ ..]) if id.is_none() => {
                id = Some(value.clone());
                flags = next;
            }
            ("--by", [value, next @ ..]) if by.is_none() => {
                by = Some(value.clone());
                flags = next;
            }
            _ => return None,
        }
    }
    Some((id, by))
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ReopenArgs {
    by: Option<String>,
    why: Option<String>,
    /// How long to wait for the answer.
    wait: Duration,
}

fn reopen_args(mut flags: &[String]) -> Option<ReopenArgs> {
    let (mut by, mut why, mut wait, mut timeout) = (None, None, false, None);
    while let [flag, rest @ ..] = flags {
        match (flag.as_str(), rest) {
            ("--by", [value, next @ ..]) if by.is_none() => {
                by = Some(value.clone());
                flags = next;
            }
            ("--why", [value, next @ ..]) if why.is_none() => {
                why = Some(value.clone());
                flags = next;
            }
            ("--wait", _) if !wait => {
                wait = true;
                flags = rest;
            }
            ("--timeout", [seconds, next @ ..]) if timeout.is_none() => {
                timeout = Some(seconds.parse::<u64>().ok().filter(|seconds| *seconds > 0)?);
                flags = next;
            }
            _ => return None,
        }
    }
    // `--wait` is what a reopen always does; it is taken as `feed ask` takes it.
    let _ = wait;
    Some(ReopenArgs {
        by,
        why,
        wait: Duration::from_secs(timeout.unwrap_or(3600)),
    })
}

/// `herdr feed reopen`: a new round of a question herdr asked with `feed ask --wait`; this
/// command waits for its answer and prints it, as `feed ask --wait` does.
fn reopen_command(reference: &str, flags: &[String]) -> std::io::Result<i32> {
    let (Some(args), Some((source, id))) = (reopen_args(flags), reference.split_once('/')) else {
        return Ok(usage());
    };
    let deadline = Instant::now() + args.wait;
    let Some(card) = read_card()? else {
        return Ok(usage());
    };
    let expires = card["expires"]
        .as_str()
        .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok());
    let method = Method::FeedReopen(FeedReopenParams {
        source: source.to_owned(),
        id: id.to_owned(),
        card,
        by: args.by,
        why: args.why,
    });
    let response = request_until(method, deadline)?;
    let Some(generation) = response["result"]["generation"].as_str() else {
        eprintln!("{response}");
        return Ok(1);
    };
    eprintln!(
        "Waiting for owner answer to {source}/{id} (round {})",
        response["result"]["round"]
    );
    let question = FeedReplyParams {
        source: source.to_owned(),
        id: id.to_owned(),
        generation: Some(generation.to_owned()),
    };
    match wait_for_reply(
        || {
            let response = request_until(Method::FeedReply(question.clone()), deadline)?;
            if response["result"]["type"] != "feed_reply" {
                return Err(std::io::Error::other(
                    "the Feed server could not read the owner answer",
                ));
            }
            Ok(response["result"]
                .get("reply")
                .filter(|reply| !reply.is_null())
                .cloned())
        },
        expires,
        deadline,
    )? {
        Ok(reply) => {
            println!(
                "{}",
                json!({"result": {"type": "feed_answered", "source": source, "id": id, "generation": generation, "reply": reply}})
            );
            Ok(0)
        }
        Err(code) => {
            println!(
                "{}",
                json!({"error": {"code": code, "message": format!("no owner answer to {source}/{id}"), "source": source, "id": id, "generation": generation}})
            );
            Ok(1)
        }
    }
}

fn usage() -> i32 {
    eprintln!("{USAGE}");
    2
}

#[derive(Debug, PartialEq, Eq)]
struct AskArgs {
    source: Option<String>,
    /// Images shown with the card (`--image`, at most four).
    images: Vec<String>,
    wait: Option<Duration>,
}

fn ask_args(mut flags: &[String]) -> Option<AskArgs> {
    let (mut source, mut wait, mut timeout) = (None, false, None);
    let mut images = Vec::new();
    while let [flag, rest @ ..] = flags {
        match (flag.as_str(), rest) {
            ("--source", [value, next @ ..]) if source.is_none() => {
                source = Some(value.clone());
                flags = next;
            }
            ("--image", [path, next @ ..]) if images.len() < crate::api::feed::MAX_CARD_IMAGES => {
                images.push(path.clone());
                flags = next;
            }
            ("--wait", _) if !wait => {
                wait = true;
                flags = rest;
            }
            ("--timeout", [seconds, next @ ..]) if timeout.is_none() => {
                let seconds = seconds.parse::<u64>().ok().filter(|seconds| *seconds > 0)?;
                timeout = Some(seconds);
                flags = next;
            }
            _ => return None,
        }
    }
    if !wait && timeout.is_some() {
        return None;
    }
    Some(AskArgs {
        source,
        images,
        wait: wait.then(|| Duration::from_secs(timeout.unwrap_or(3600))),
    })
}

fn done_args(mut flags: &[String]) -> Option<(&str, FeedReceiptStatus, &str, Option<&str>, bool)> {
    let (mut answer, mut failed, mut text, mut by, mut local) = (None, false, None, None, false);
    while let [flag, rest @ ..] = flags {
        match (flag.as_str(), rest) {
            ("--answer", [value, next @ ..]) if answer.is_none() => {
                answer = Some(value.as_str());
                flags = next;
            }
            ("--text", [value, next @ ..]) if text.is_none() => {
                text = Some(value.as_str());
                flags = next;
            }
            ("--by", [value, next @ ..]) if by.is_none() => {
                by = Some(value.as_str());
                flags = next;
            }
            ("--failed", _) if !failed => {
                failed = true;
                flags = rest;
            }
            ("--local", _) if !local => {
                local = true;
                flags = rest;
            }
            _ => return None,
        }
    }
    let status = if failed {
        FeedReceiptStatus::Failed
    } else {
        FeedReceiptStatus::Done
    };
    Some((answer?, status, text?, by, local))
}

fn recover_args(mut flags: &[String]) -> Option<(&str, bool)> {
    let (mut answer, mut local) = (None, false);
    while let [flag, rest @ ..] = flags {
        match (flag.as_str(), rest) {
            ("--answer", [value, next @ ..]) if answer.is_none() => {
                answer = Some(value.as_str());
                flags = next;
            }
            ("--local", _) if !local => {
                local = true;
                flags = rest;
            }
            _ => return None,
        }
    }
    Some((answer?, local))
}

fn ask_command(flags: &[String]) -> std::io::Result<i32> {
    let Some(args) = ask_args(flags) else {
        return Ok(usage());
    };
    // A wait's deadline starts now: posting the question and every look share it.
    let deadline = args.wait.map(|timeout| Instant::now() + timeout);
    let mut text = String::new();
    std::io::stdin()
        .take(256 * 1024 + 1)
        .read_to_string(&mut text)?;
    let card: Value = match serde_json::from_str(&text) {
        Ok(card) => card,
        Err(parse) => {
            eprintln!("the card on stdin is not JSON: {parse}");
            return Ok(usage());
        }
    };
    let expires = card["expires"]
        .as_str()
        .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok());
    // A distinct method fails closed on an older daemon, even if the daemon
    // changes between status probing and request dispatch.
    let method = if !args.images.is_empty() {
        let images = match upload_images(&args.images) {
            Ok(images) => images,
            Err(refused) => {
                eprintln!("{}", json!({"error": refused}));
                return Ok(1);
            }
        };
        Method::FeedAskImages(FeedAskImagesParams {
            card,
            source: args.source,
            wait: args.wait.is_some(),
            caller_pane_id: args.wait.is_none().then(super::gram::env_pane_id).flatten(),
            images,
        })
    } else if args.wait.is_some() {
        Method::FeedAskWait(FeedAskWaitParams {
            card,
            source: args.source,
            pending_images: None,
        })
    } else {
        Method::FeedAsk(FeedAskParams {
            card,
            source: args.source,
            caller_pane_id: super::gram::env_pane_id(),
            caller_pids: Vec::new(),
            pending_images: None,
        })
    };
    let uploads: Vec<String> = match &method {
        Method::FeedAskImages(params) => params
            .images
            .iter()
            .map(|image| image.upload_id.clone())
            .collect(),
        _ => Vec::new(),
    };
    let Some(deadline) = deadline else {
        return super::print_response(&older_server(request(method)?, &uploads));
    };
    let response = match request_until(method, deadline)
        .map(|response| older_server(response, &uploads))
    {
        Ok(response) => response,
        Err(_) if Instant::now() >= deadline => {
            println!(
                "{}",
                json!({"error": {"code": "feed_wait_timeout", "message": "the Feed server did not answer in time; the question may have been posted"}})
            );
            return Ok(1);
        }
        Err(err) => return Err(err),
    };
    let (Some(source), Some(id)) = (
        response["result"]["source"].as_str(),
        response["result"]["id"].as_str(),
    ) else {
        eprintln!("{response}");
        return Ok(1);
    };
    // A caller can recover this question even if the waiter is interrupted.
    eprintln!("Waiting for owner answer to {source}/{id}");
    let card = FeedReplyParams {
        source: source.to_owned(),
        id: id.to_owned(),
        // herdr names the question it posts by its id.
        generation: Some(id.to_owned()),
    };
    match wait_for_reply(
        || {
            let response = request_until(Method::FeedReply(card.clone()), deadline)?;
            if response["result"]["type"] != "feed_reply" {
                return Err(std::io::Error::other(
                    "the Feed server could not read the owner answer",
                ));
            }
            Ok(response["result"]
                .get("reply")
                .filter(|reply| !reply.is_null())
                .cloned())
        },
        expires,
        deadline,
    )? {
        Ok(reply) => {
            println!(
                "{}",
                json!({"result": {"type": "feed_answered", "source": source, "id": id, "reply": reply}})
            );
            Ok(0)
        }
        Err(code) => {
            println!(
                "{}",
                json!({"error": {"code": code, "message": format!("no owner answer to {source}/{id}"), "source": source, "id": id}})
            );
            Ok(1)
        }
    }
}

/// A refused `feed.ask_images` leaves its uploads to nobody: they are discarded (one the
/// server took already is not there). An older server refuses it as an unknown method,
/// which is said plainly.
fn older_server(response: Value, uploads: &[String]) -> Value {
    if response.get("error").is_none() {
        return response;
    }
    discard_uploads(uploads);
    let unknown = response["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("unknown variant `feed.ask_images`"));
    if !unknown {
        return response;
    }
    json!({"error": {"code": "feed_images_unsupported", "message":
        "the herdr server here is too old for card images; update it and restart it. Nothing was posted."}})
}

fn discard_uploads(uploads: &[String]) {
    for upload_id in uploads {
        let _ = crate::persist::gram_files::discard_staged(upload_id);
    }
}

/// Stages each image the asker named in this machine's Gram upload staging, for
/// `feed.ask_images`, which checks them. Written here, not over the socket: the Feed server
/// is this machine's, while `gram.upload_chunk` may be relayed to another, and a file write
/// does not wait on a server. Read as the asker: only a regular file of at most 5 MiB. One
/// that fails discards every upload begun.
fn upload_images(paths: &[String]) -> Result<Vec<FeedImageUpload>, Value> {
    const MAX_BYTES: u64 = 5 * 1024 * 1024;
    let mut images: Vec<FeedImageUpload> = Vec::new();
    let mut begun: Vec<String> = Vec::new();
    let refuse = |code: &str, message: String, begun: &[String]| {
        discard_uploads(begun);
        json!({"code": code, "message": message})
    };
    for path in paths {
        let path = std::path::Path::new(path);
        let shown = path.display();
        let read = (|| {
            // Checked before opening: a FIFO would block the open.
            if !std::fs::metadata(path)?.is_file() {
                return Err(std::io::Error::other("not a file"));
            }
            let mut bytes = Vec::new();
            std::fs::File::open(path)?
                .take(MAX_BYTES + 1)
                .read_to_end(&mut bytes)?;
            Ok(bytes)
        })();
        let bytes = match read {
            Ok(bytes) if bytes.len() as u64 <= MAX_BYTES => bytes,
            Ok(_) => {
                return Err(refuse(
                    "feed_image_refused",
                    format!("{shown}: larger than 5 MiB"),
                    &begun,
                ))
            }
            Err(err) => {
                return Err(refuse(
                    "feed_image_refused",
                    format!("{shown}: {err}"),
                    &begun,
                ))
            }
        };
        let upload_id = format!("feed-{}", crate::persist::gram::new_id());
        begun.push(upload_id.clone());
        for (index, piece) in bytes.chunks(512 * 1024).enumerate() {
            let offset = (index * 512 * 1024) as u64;
            if let Err(err) = crate::persist::gram_files::append_chunk(&upload_id, offset, piece) {
                return Err(refuse(
                    "feed_image_upload_failed",
                    format!("{shown}: {err}"),
                    &begun,
                ));
            }
        }
        images.push(FeedImageUpload {
            upload_id,
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        });
    }
    Ok(images)
}

fn request(method: Method) -> std::io::Result<Value> {
    super::send_request(&Request {
        id: format!("cli:feed:{}", crate::persist::gram::new_id()),
        method,
    })
}

/// One request, within what is left before `deadline`.
fn request_until(method: Method, deadline: Instant) -> std::io::Result<Value> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "the wait ran out",
        ));
    }
    super::send_request_within(
        &Request {
            id: format!("cli:feed:{}", crate::persist::gram::new_id()),
            method,
        },
        left,
    )
}

fn wait_for_reply(
    mut lookup: impl FnMut() -> std::io::Result<Option<Value>>,
    expires: Option<OffsetDateTime>,
    deadline: Instant,
) -> std::io::Result<Result<Value, &'static str>> {
    loop {
        match lookup() {
            Ok(Some(reply)) => return Ok(Ok(reply)),
            Ok(None) => {}
            // A look the deadline cut short is the wait running out.
            Err(_) if Instant::now() >= deadline => return Ok(Err("feed_wait_timeout")),
            Err(err) => return Err(err),
        }
        if expires.is_some_and(|expires| OffsetDateTime::now_utc() >= expires) {
            return Ok(Err("feed_expired"));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Err("feed_wait_timeout"));
        }
        std::thread::sleep(left.min(Duration::from_millis(500)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn feed_wait_and_receipt_flags_are_explicit() {
        assert_eq!(
            ask_args(&flags(&["--wait", "--source", "x", "--timeout", "10"])),
            Some(AskArgs {
                source: Some("x".into()),
                images: Vec::new(),
                wait: Some(Duration::from_secs(10))
            }),
        );
        assert!(ask_args(&flags(&["--timeout", "10"])).is_none());
        assert!(ask_args(&flags(&["--source", "x", "--source", "y"])).is_none());
        assert_eq!(
            ask_args(&flags(&["--image", "a.png", "--image", "b.jpg"])).map(|args| args.images),
            Some(vec!["a.png".to_owned(), "b.jpg".to_owned()])
        );
        assert!(ask_args(&flags(&[
            "--image", "1", "--image", "2", "--image", "3", "--image", "4", "--image", "5"
        ]))
        .is_none());
        assert_eq!(
            done_args(&flags(&[
                "--failed",
                "--answer",
                "id",
                "--by",
                "worker",
                "--text",
                "could not complete"
            ])),
            Some((
                "id",
                FeedReceiptStatus::Failed,
                "could not complete",
                Some("worker"),
                false
            ))
        );
        assert!(done_args(&flags(&["--text", "done"])).is_none());
        assert_eq!(
            recover_args(&flags(&["--answer", "id"])),
            Some(("id", false))
        );
        assert_eq!(
            recover_args(&flags(&["--answer", "id", "--local"])),
            Some(("id", true))
        );
        assert!(recover_args(&flags(&["--confirm-not-executed", "--answer", "id"])).is_none());
        assert!(recover_args(&flags(&["--local"])).is_none());
        assert!(recover_args(&flags(&["--answer", "a", "--answer", "b"])).is_none());
    }

    #[test]
    fn feed_trace_reopen_and_post_flags_are_explicit() {
        let args = trace_args(&flags(&[
            "--kind",
            "merged",
            "--text",
            "PR merged",
            "--by",
            "w12",
            "--meta",
            "pr=wwelder/herdr#36",
            "--meta",
            "commit=abc",
            "--key",
            "t1",
            "--answer",
            "1-a",
        ]))
        .unwrap();
        assert_eq!(args.kind.as_deref(), Some("merged"));
        assert_eq!(args.meta.len(), 2);
        assert_eq!(args.answer.as_deref(), Some("1-a"));
        assert!(!args.local);
        // kind and text are required; answer and generation exclude each other; a meta
        // key is named once.
        assert!(trace_args(&flags(&["--kind", "note"])).is_none());
        assert!(trace_args(&flags(&["--text", "x"])).is_none());
        assert!(trace_args(&flags(&[
            "--kind",
            "note",
            "--text",
            "x",
            "--answer",
            "a",
            "--generation",
            "g"
        ]))
        .is_none());
        assert!(trace_args(&flags(&[
            "--kind", "note", "--text", "x", "--meta", "pr=1", "--meta", "pr=2"
        ]))
        .is_none());
        assert!(trace_args(&flags(&[
            "--kind", "note", "--text", "x", "--meta", "novalue"
        ]))
        .is_none());
        assert!(
            trace_args(&flags(&["--kind", "note", "--text", "x", "--local"]))
                .unwrap()
                .local
        );

        assert_eq!(
            reopen_args(&flags(&[
                "--wait",
                "--timeout",
                "30",
                "--by",
                "safety-orch"
            ])),
            Some(ReopenArgs {
                by: Some("safety-orch".into()),
                why: None,
                wait: Duration::from_secs(30),
            })
        );
        assert_eq!(
            reopen_args(&flags(&["--why", "next step"])).map(|args| args.wait),
            Some(Duration::from_secs(3600))
        );
        assert!(reopen_args(&flags(&["--timeout", "0"])).is_none());
        assert_eq!(
            followup_args(&flags(&["--text", "-", "--generation", "g2"])),
            Some(("-".to_owned(), Some("g2".to_owned())))
        );
        assert!(followup_args(&flags(&["--generation", "g2"])).is_none());
        assert_eq!(
            post_args(&flags(&["--id", "card-1", "--by", "growth"])),
            Some((Some("card-1".into()), Some("growth".into())))
        );
        assert!(post_args(&flags(&["--id", "a", "--id", "b"])).is_none());
    }

    #[test]
    fn feed_wait_returns_existing_answer_and_distinguishes_expiry_from_timeout() {
        let now = OffsetDateTime::now_utc();
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(
            wait_for_reply(|| Ok(None), Some(now), later).unwrap(),
            Err("feed_expired")
        );
        assert_eq!(
            wait_for_reply(|| Ok(None), None, Instant::now()).unwrap(),
            Err("feed_wait_timeout")
        );
        assert_eq!(
            wait_for_reply(
                || Ok(Some(json!({"answer":"test-token"}))),
                Some(now),
                Instant::now()
            )
            .unwrap()
            .unwrap()["answer"],
            "test-token",
        );
        // A look that fails before the deadline is an error; one the deadline cut short
        // is the wait running out.
        assert!(wait_for_reply(|| Err(std::io::Error::other("refused")), None, later).is_err());
        assert_eq!(
            wait_for_reply(
                || Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "stalled")),
                None,
                Instant::now()
            )
            .unwrap(),
            Err("feed_wait_timeout")
        );
        assert_eq!(
            request_until(Method::FeedPending(Default::default()), Instant::now())
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::TimedOut
        );
    }
}
