use std::io::Read;
use std::time::{Duration, Instant};

use crate::api::schema::{
    FeedAskParams, FeedCardRef, FeedReceiptParams, FeedReceiptStatus, Method, Request,
};
use serde_json::{json, Value};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const USAGE: &str = "usage: herdr feed ask [--source NAME] [--wait [--timeout SECONDS]] < card.json
       herdr feed done SOURCE/ID --answer TOKEN --text RESULT [--failed] [--by NAME] [--local]
       herdr feed reply SOURCE/ID | herdr feed pending";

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
        [reply, reference] if reply == "reply" => {
            let Some((source, id)) = reference.split_once('/') else {
                return Ok(usage());
            };
            super::print_response(&request(Method::FeedReply(FeedCardRef {
                source: source.into(),
                id: id.into(),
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
    wait: Option<Duration>,
}

fn ask_args(mut flags: &[String]) -> Option<AskArgs> {
    let (mut source, mut wait, mut timeout) = (None, false, None);
    while let [flag, rest @ ..] = flags {
        match (flag.as_str(), rest) {
            ("--source", [value, next @ ..]) if source.is_none() => {
                source = Some(value.clone());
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

fn ask_command(flags: &[String]) -> std::io::Result<i32> {
    let Some(args) = ask_args(flags) else {
        return Ok(usage());
    };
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
    if args.wait.is_some() {
        // An old daemon would ignore the wait field and could run a source hook.
        // Detect support on the same selected server before creating any question.
        let probe = request(Method::FeedReply(FeedCardRef {
            source: String::new(),
            id: String::new(),
        }))?;
        if probe["result"]["type"] != "feed_reply" {
            eprintln!("the selected Feed server does not support feed ask --wait");
            return Ok(1);
        }
    }
    let response = request(Method::FeedAsk(FeedAskParams {
        card,
        source: args.source,
        caller_pane_id: if args.wait.is_none() {
            super::gram::env_pane_id()
        } else {
            None
        },
        caller_pids: Vec::new(),
        wait: args.wait.is_some(),
    }))?;
    let Some(timeout) = args.wait else {
        return super::print_response(&response);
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
    let card = FeedCardRef {
        source: source.to_owned(),
        id: id.to_owned(),
    };
    match wait_for_reply(
        || {
            let response = request(Method::FeedReply(card.clone()))?;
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
        timeout,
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

fn wait_for_reply(
    mut lookup: impl FnMut() -> std::io::Result<Option<Value>>,
    expires: Option<OffsetDateTime>,
    timeout: Duration,
) -> std::io::Result<Result<Value, &'static str>> {
    let started = Instant::now();
    loop {
        if let Some(reply) = lookup()? {
            return Ok(Ok(reply));
        }
        if expires.is_some_and(|expires| OffsetDateTime::now_utc() >= expires) {
            return Ok(Err("feed_expired"));
        }
        let left = timeout.saturating_sub(started.elapsed());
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
                wait: Some(Duration::from_secs(10))
            }),
        );
        assert!(ask_args(&flags(&["--timeout", "10"])).is_none());
        assert!(ask_args(&flags(&["--source", "x", "--source", "y"])).is_none());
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
    }

    #[test]
    fn feed_wait_returns_existing_answer_and_distinguishes_expiry_from_timeout() {
        let now = OffsetDateTime::now_utc();
        assert_eq!(
            wait_for_reply(|| Ok(None), Some(now), Duration::ZERO).unwrap(),
            Err("feed_expired")
        );
        assert_eq!(
            wait_for_reply(|| Ok(None), None, Duration::ZERO).unwrap(),
            Err("feed_wait_timeout")
        );
        assert_eq!(
            wait_for_reply(
                || Ok(Some(json!({"answer":"test-token"}))),
                Some(now),
                Duration::ZERO
            )
            .unwrap()
            .unwrap()["answer"],
            "test-token",
        );
    }
}
