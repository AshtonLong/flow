//! A model served on this computer (or the user's network) with the OpenAI chat
//! API: Ollama, LM Studio, llama.cpp and others.

use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::prompt::system;
use crate::{AgentError, ErrorKind};

const LIST_TIMEOUT: Duration = Duration::from_secs(4);
/// Room for a long rewrite and for models that reason first.
const MAX_TOKENS: u32 = 4096;

fn unreachable(url: &str) -> AgentError {
    AgentError::new(ErrorKind::NotFound, format!("No model server answers at {url}"))
}

/// The ids of the models the server has.
pub(crate) async fn models(http: &reqwest::Client, url: &str) -> Result<Vec<String>, AgentError> {
    let url = url.trim_end_matches('/');
    let request = http.get(format!("{url}/models")).timeout(LIST_TIMEOUT).send();
    let response = request.await.map_err(|_| unreachable(url))?;
    if !response.status().is_success() {
        return Err(AgentError::failed(format!("The model server at {url} answered {}", response.status().as_u16())));
    }
    let list: Value = response.json().await.map_err(|_| unreachable(url))?;
    let models = list.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(models.iter().filter_map(|m| m.get("id")?.as_str().map(str::to_string)).collect())
}

/// Asks `model` (the server's first when empty) for a reply to `prompt`.
pub(crate) async fn ask(
    http: &reqwest::Client,
    url: &str,
    model: &str,
    prompt: &str,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<String, AgentError> {
    let work = async {
        let model = match model {
            "" => models(http, url).await?.into_iter().next().ok_or_else(|| {
                AgentError::new(ErrorKind::NotFound, "The local server has no models: download one first")
            })?,
            model => model.to_string(),
        };
        let url = url.trim_end_matches('/');
        let body = json!({
            "model": model,
            "messages": [{ "role": "system", "content": system(false) }, { "role": "user", "content": prompt }],
            "temperature": 0.3,
            "max_tokens": MAX_TOKENS,
        });
        let sent = http.post(format!("{url}/chat/completions")).json(&body).send();
        let response = sent.await.map_err(|_| unreachable(url))?;
        let status = response.status();
        let reply: Value = response.json().await.unwrap_or_default();
        if !status.is_success() {
            let reason = reply.pointer("/error/message").and_then(Value::as_str).unwrap_or("no reason given");
            let reason: String = reason.chars().take(200).collect();
            return Err(AgentError::failed(format!("Local model: {reason} ({})", status.as_u16())));
        }
        let text = reply.pointer("/choices/0/message/content").and_then(Value::as_str);
        text.map(str::to_string).ok_or_else(|| AgentError::failed("The local model gave no answer"))
    };
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(AgentError::cancelled()),
        result = work => result,
        () = tokio::time::sleep(timeout) => Err(AgentError::new(ErrorKind::Timeout, "The local model took too long")),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Answers each connection with the next body; returns the address and the requests seen.
    async fn server(replies: Vec<(u16, Value)>) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0u8; 8192];
                    let n = socket.read(&mut chunk).await.unwrap();
                    request.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&request).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
                    let length = head
                        .lines()
                        .find_map(|l| l.to_lowercase().strip_prefix("content-length: ").map(str::to_string))
                        .map_or(0, |n| n.parse::<usize>().unwrap());
                    if body.len() >= length {
                        break;
                    }
                }
                seen.push(String::from_utf8_lossy(&request).into_owned());
                let body = body.to_string();
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all((head + &body).as_bytes()).await.unwrap();
            }
            seen
        });
        (url, task)
    }

    fn client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    async fn asked(url: &str, model: &str) -> Result<String, AgentError> {
        ask(&client(), url, model, "PROMPT", Duration::from_secs(10), &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn uses_the_servers_first_model_when_none_is_picked() {
        let answer = json!({ "choices": [{ "message": { "content": "<insert>x</insert>" } }] });
        let (url, task) =
            server(vec![(200, json!({ "data": [{ "id": "llama" }, { "id": "b" }] })), (200, answer)]).await;
        assert_eq!(asked(&url, "").await.unwrap(), "<insert>x</insert>");
        let seen = task.await.unwrap();
        assert!(seen[0].starts_with("GET /v1/models "));
        assert!(seen[1].starts_with("POST /v1/chat/completions "));
        assert!(seen[1].contains("\"model\":\"llama\"") && seen[1].contains("PROMPT"));
    }

    #[tokio::test]
    async fn says_what_is_wrong() {
        let (url, _task) = server(vec![(404, json!({ "error": { "message": "model not found" } }))]).await;
        assert_eq!(asked(&url, "m").await.unwrap_err().to_string(), "Local model: model not found (404)");
        let (url, _task) = server(vec![(200, json!({ "data": [] }))]).await;
        assert_eq!(asked(&url, "").await.unwrap_err().kind, ErrorKind::NotFound);
        let err = asked("http://127.0.0.1:1/v1", "m").await.unwrap_err();
        assert_eq!(err.to_string(), "No model server answers at http://127.0.0.1:1/v1");
    }
}
