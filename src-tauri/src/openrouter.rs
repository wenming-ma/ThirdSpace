use crate::config::Config;
use crate::prompt;
use crate::ModelInfo;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use tracing::{debug, error, info, warn};

const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
const CONNECT_RETRY_DELAY: Duration = Duration::from_millis(300);

#[derive(Debug, Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<Message>,
    reasoning: Reasoning,
}

#[derive(Debug, Serialize, Deserialize)]
struct Message {
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct Reasoning {
    enabled: bool,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: Message,
}

async fn send_translation_request(
    build_request: impl Fn() -> reqwest::RequestBuilder,
) -> Result<(reqwest::Response, u8)> {
    let mut attempt = 1;
    loop {
        let start = Instant::now();
        match build_request().send().await {
            Ok(response) => return Ok((response, attempt)),
            Err(err) => {
                // After connecting, a lost response can belong to an already billed generation.
                let retry = attempt == 1 && err.is_connect();
                let err = anyhow::Error::new(err).context("send OpenRouter request");
                let elapsed_ms = start.elapsed().as_millis();
                if !retry {
                    error!(attempt, elapsed_ms, error = %format_args!("{err:#}"), "OpenRouter request failed");
                    return Err(err);
                }
                warn!(attempt, elapsed_ms, error = %format_args!("{err:#}"), "Retrying OpenRouter connection");
                tokio::time::sleep(CONNECT_RETRY_DELAY).await;
                attempt += 1;
            }
        }
    }
}

pub async fn translate(client: &reqwest::Client, config: &Config, input: &str) -> Result<String> {
    if config.api_key.trim().is_empty() {
        return Err(anyhow!("API key is empty"));
    }

    let prompt = prompt::build_prompt(input, &config.target_language);
    info!(
        model = %config.model,
        target_language = %config.target_language,
        reasoning = config.reasoning_enabled,
        input_len = input.len(),
        prompt_len = prompt.len(),
        input_preview = %preview(input, 200),
        "OpenRouter request prepared"
    );
    let request = ChatRequest {
        model: config.model.clone(),
        messages: vec![Message {
            role: "user".to_string(),
            content: prompt,
        }],
        reasoning: Reasoning {
            enabled: config.reasoning_enabled,
        },
    };

    let start = Instant::now();
    let (response, attempt) = send_translation_request(|| {
        client
            .post(OPENROUTER_URL)
            .bearer_auth(&config.api_key)
            .json(&request)
    })
    .await?;

    let status = response.status();
    let body = response.text().await.context("read response body");
    let body = match body {
        Ok(body) => body,
        Err(e) => {
            error!(
                error = %format_args!("{e:#}"),
                attempt,
                status = %status,
                elapsed_ms = start.elapsed().as_millis(),
                "OpenRouter response read failed"
            );
            return Err(e);
        }
    };
    let duration_ms = start.elapsed().as_millis();

    if !status.is_success() {
        error!(
            attempt,
            status = %status,
            duration_ms,
            body_preview = %preview(&body, 400),
            "OpenRouter request failed"
        );
        return Err(anyhow!("OpenRouter error {}: {}", status, body));
    }

    info!(status = %status, duration_ms, attempt, "OpenRouter response received");

    let parsed: ChatResponse = match serde_json::from_str(&body).context("parse response json") {
        Ok(parsed) => parsed,
        Err(e) => {
            error!(
                error = %e,
                body_preview = %preview(&body, 400),
                "OpenRouter response parse failed"
            );
            return Err(e);
        }
    };
    let content = match parsed.choices.first() {
        Some(choice) => choice.message.content.as_str(),
        None => {
            error!(
                body_preview = %preview(&body, 400),
                "OpenRouter response missing choices"
            );
            return Err(anyhow!("OpenRouter response missing choices"));
        }
    };

    debug!(
        response_len = content.len(),
        response_preview = %preview(content, 400),
        "OpenRouter response parsed"
    );

    let extracted = match prompt::extract_translation(content) {
        Some(extracted) => extracted,
        None => {
            error!(
                response_preview = %preview(content, 400),
                "OpenRouter response missing translation markers"
            );
            return Err(anyhow!("Missing translation markers in response"));
        }
    };

    info!(
        translated_len = extracted.len(),
        translated_preview = %preview(&extracted, 200),
        "OpenRouter translation extracted"
    );

    Ok(extracted)
}

fn preview(input: &str, limit: usize) -> String {
    let cleaned = input.replace('\n', " ").replace('\r', " ");
    let mut out = String::new();
    let mut chars = cleaned.chars();
    for _ in 0..limit {
        if let Some(ch) = chars.next() {
            out.push(ch);
        } else {
            return out;
        }
    }
    if chars.next().is_some() {
        out.push_str("...");
    }
    out
}

#[derive(Debug, Deserialize)]
struct ModelsResponse {
    data: Vec<ModelData>,
}

#[derive(Debug, Deserialize)]
struct ModelData {
    id: String,
    name: String,
}

pub async fn fetch_models(client: &reqwest::Client, api_key: &str) -> Result<Vec<ModelInfo>> {
    let start = Instant::now();

    debug!("Fetching models from OpenRouter");

    let response = client
        .get(OPENROUTER_MODELS_URL)
        .bearer_auth(api_key)
        .send()
        .await
        .context("send OpenRouter models request")?;

    let status = response.status();
    let body = response.text().await.context("read models response body")?;

    let duration_ms = start.elapsed().as_millis();

    if !status.is_success() {
        error!(
            status = %status,
            duration_ms,
            body_preview = %preview(&body, 400),
            "OpenRouter models request failed"
        );
        return Err(anyhow!("OpenRouter error {}: {}", status, body));
    }

    info!(status = %status, duration_ms, "OpenRouter models response received");

    let parsed: ModelsResponse = serde_json::from_str(&body).context("parse models response")?;

    let models: Vec<ModelInfo> = parsed
        .data
        .into_iter()
        .map(|m| ModelInfo {
            id: m.id,
            name: m.name,
        })
        .collect();

    info!(count = models.len(), "Models parsed successfully");
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::send_translation_request;
    use std::cell::Cell;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::thread;

    #[tokio::test]
    async fn connection_failure_gets_only_one_additional_attempt() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let attempts = Cell::new(0);
        let result = send_translation_request(|| {
            attempts.set(attempts.get() + 1);
            client.post("http://127.0.0.1:0/")
        })
        .await;
        let error = result.unwrap_err();
        assert!(error.downcast_ref::<reqwest::Error>().unwrap().is_connect());
        assert_eq!(attempts.get(), 2);
    }

    #[tokio::test]
    async fn losing_the_response_after_the_post_is_not_retried() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut request = BufReader::new(stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(request.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = [0u8; 4];
            request.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"test");
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let attempts = Cell::new(0);
        let result = send_translation_request(|| {
            attempts.set(attempts.get() + 1);
            client.post(url.as_str()).body("test")
        })
        .await;
        server.join().unwrap();
        assert!(result.is_err());
        assert_eq!(attempts.get(), 1);
    }
}
