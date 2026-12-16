use std::io::Read;
use std::time::{Duration, Instant};

use crate::api::schema::{
    FeedAskParams, FeedAskWaitParams, FeedImageParams, FeedReceiptParams, FeedReceiptStatus,
    FeedRecoverParams, FeedReplyParams, Method, Request,
};
use serde_json::{json, Value};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const USAGE: &str = "usage: herdr feed ask [--source NAME] [--image PATH]... [--wait [--timeout SECONDS]] < card.json
       herdr feed done SOURCE/ID --answer TOKEN --text RESULT [--failed] [--by NAME] [--local]
       herdr feed recover SOURCE/ID --answer TOKEN [--local]
       herdr feed reply SOURCE/ID [--generation GENERATION] | herdr feed pending";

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
            let by = by.map(str::to_owned).unwrap_or_else(|| {
                std::env::var("USER")
                    .or_else(|_| std::env::var("USERNAME"))
                    .ok()
                    .filter(|user| !user.trim().is_empty())
                    .unwrap_or_else(|| "local asker".to_owned())
            });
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
        _ => Ok(usage()),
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
    let mut card: Value = match serde_json::from_str(&text) {
        Ok(card) => card,
        Err(parse) => {
            eprintln!("the card on stdin is not JSON: {parse}");
            return Ok(usage());
        }
    };
    if !args.images.is_empty() {
        // Staged here, as the asker: the server only checks that each is staged.
        let mut images = Vec::new();
        for path in &args.images {
            match crate::api::feed::stage_image(std::path::Path::new(path)) {
                Ok(image) => images.push(image),
                Err(refused) => {
                    eprintln!(
                        "{}",
                        json!({"error": {"code": "feed_image_refused", "message": refused}})
                    );
                    return Ok(1);
                }
            }
        }
        match card.as_object_mut() {
            Some(object) => {
                object.insert("images".into(), Value::Array(images));
            }
            None => {
                eprintln!("the card on stdin is not a JSON object");
                return Ok(usage());
            }
        }
    }
    // An older server takes a card's images but cannot serve them: ask it for one first,
    // whether `--image` or the card on stdin listed them.
    if let Some(first) = card["images"].as_array().and_then(|images| images.first()) {
        let probe = Method::FeedImage(FeedImageParams {
            sha256: first["sha256"].as_str().unwrap_or_default().to_owned(),
            offset: first["size"].as_u64().unwrap_or_default(),
        });
        let answer = match deadline {
            Some(deadline) => match request_until(probe, deadline) {
                Ok(answer) => answer,
                Err(_) if Instant::now() >= deadline => {
                    println!(
                        "{}",
                        json!({"error": {"code": "feed_wait_timeout", "message": "the Feed server did not answer in time; nothing was posted"}})
                    );
                    return Ok(1);
                }
                Err(err) => return Err(err),
            },
            None => request(probe)?,
        };
        if let Some(refused) = answer.get("error") {
            eprintln!(
                "{}",
                json!({"error": {"code": "feed_images_unsupported", "message": format!(
                    "the herdr server here cannot show this card's images; update it and restart it ({})",
                    refused["code"].as_str().unwrap_or("no answer")
                )}})
            );
            return Ok(1);
        }
    }
    let expires = card["expires"]
        .as_str()
        .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok());
    // A distinct method fails closed on an older daemon, even if the daemon
    // changes between status probing and request dispatch.
    let method = if args.wait.is_some() {
        Method::FeedAskWait(FeedAskWaitParams {
            card,
            source: args.source,
        })
    } else {
        Method::FeedAsk(FeedAskParams {
            card,
            source: args.source,
            caller_pane_id: super::gram::env_pane_id(),
            caller_pids: Vec::new(),
        })
    };
    let Some(deadline) = deadline else {
        return super::print_response(&request(method)?);
    };
    let response = match request_until(method, deadline) {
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
