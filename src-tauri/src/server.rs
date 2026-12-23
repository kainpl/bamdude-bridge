//! One way to talk to the BamDude server, and one way to read its refusals.
//!
//! ⚠️ **Every request has an end.** `reqwest::Client::new()` waits for an answer
//! forever: a server that lost power in the middle of a poll froze the label
//! loop until the app was restarted, with nothing on screen saying so.

use std::time::Duration;

/// How long to wait for the server to pick up at all.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The whole of a small request: a poll, a result, a connection test.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The part of an upload that does not depend on the file: the server reads,
/// checks and stores it before it answers.
const UPLOAD_BASE_TIMEOUT: Duration = Duration::from_secs(300);

/// The slowest link an upload is still given time for: 250 kB/s, poor Wi-Fi.
const UPLOAD_MIN_BYTES_PER_SECOND: u64 = 250_000;

/// Notices a server that is gone while nothing is being sent.
const KEEPALIVE: Duration = Duration::from_secs(20);

/// Longest refusal shown. The server's sentences are short; a proxy's page is not.
const MAX_MESSAGE_CHARS: usize = 300;

/// A client for polls, results and the connection test.
pub fn client() -> reqwest::Client {
    build(REQUEST_TIMEOUT)
}

/// A client for one upload of `bytes`, with time in proportion to its size.
pub fn upload_client(bytes: u64) -> reqwest::Client {
    build(upload_timeout(bytes))
}

fn build(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(timeout)
        .tcp_keepalive(KEEPALIVE)
        .build()
        // The same condition `Client::new()` panics on: no TLS backend.
        .expect("the HTTP client could not be built")
}

fn upload_timeout(bytes: u64) -> Duration {
    UPLOAD_BASE_TIMEOUT + Duration::from_secs(bytes / UPLOAD_MIN_BYTES_PER_SECOND)
}

/// The sentence a refusal carries, or `None` when it carries nothing a person
/// can read.
///
/// BamDude answers `{"detail": "sentence"}` or
/// `{"detail": {"error": "code", "message": "sentence"}}`. Anything else comes
/// from something in front of it: a line of plain text is passed on, a page of
/// HTML is not.
pub fn refusal_message(body: &str) -> Option<String> {
    let body = body.trim();
    let sentence = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(parsed) => {
            let detail = parsed.get("detail")?;
            detail
                .as_str()
                .or_else(|| detail.get("message")?.as_str())?
                .trim()
                .to_owned()
        }
        Err(_) if body.starts_with(['<', '{', '[']) => return None,
        Err(_) => body.to_owned(),
    };
    if sentence.is_empty() {
        return None;
    }
    Some(sentence.chars().take(MAX_MESSAGE_CHARS).collect())
}

/// The refusal in `response`, ready to follow a status: `": sentence"`, or
/// nothing.
pub async fn refusal_suffix(response: reqwest::Response) -> String {
    response
        .text()
        .await
        .ok()
        .and_then(|body| refusal_message(&body))
        .map(|message| format!(": {message}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_detail_is_the_sentence() {
        assert_eq!(
            refusal_message(r#"{"detail":"Invalid API key"}"#).as_deref(),
            Some("Invalid API key")
        );
    }

    #[test]
    fn a_coded_detail_gives_its_message_and_not_its_code() {
        let body = r#"{"detail":{"error":"library_file_service_unavailable","message":"Try again in a minute."}}"#;
        assert_eq!(
            refusal_message(body).as_deref(),
            Some("Try again in a minute.")
        );
    }

    #[test]
    fn json_without_a_sentence_is_not_shown_raw() {
        assert_eq!(refusal_message(r#"{"detail":[{"loc":["body"]}]}"#), None);
        assert_eq!(refusal_message(r#"{"ok":false}"#), None);
        assert_eq!(refusal_message(r#"{"detail":""}"#), None);
        assert_eq!(refusal_message(""), None);
    }

    #[test]
    fn a_proxys_line_is_passed_on_and_its_page_is_not() {
        assert_eq!(
            refusal_message("upstream is down\n").as_deref(),
            Some("upstream is down")
        );
        assert_eq!(refusal_message("<html><body>502</body></html>"), None);
    }

    #[test]
    fn a_long_refusal_is_cut_between_characters() {
        let long = "ї".repeat(MAX_MESSAGE_CHARS * 2);
        assert_eq!(
            refusal_message(&long).unwrap().chars().count(),
            MAX_MESSAGE_CHARS
        );
    }

    #[test]
    fn a_big_file_is_given_more_time_than_a_small_one() {
        assert_eq!(upload_timeout(0), UPLOAD_BASE_TIMEOUT);
        assert_eq!(
            upload_timeout(250_000_000),
            UPLOAD_BASE_TIMEOUT + Duration::from_secs(1000)
        );
    }

    #[tokio::test]
    async fn a_server_that_takes_the_request_and_never_answers_does_not_hold_us() {
        // Bound and never read from: the system completes the connection, and
        // nobody ever says anything on it.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", silent.local_addr().unwrap());

        let error = build(Duration::from_millis(200))
            .get(url)
            .send()
            .await
            .unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
    }
}
