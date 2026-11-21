// audio/transcription/openai_compatible_provider.rs
//
// Live transcription through an OpenAI-compatible HTTP endpoint
// (POST <url> with a multipart `file`, answered by JSON {"text": ...}), such as
// a local whisper router. Each speech segment is sent as a 16-bit PCM WAV.

use super::provider::{TranscriptionError, TranscriptionProvider, TranscriptResult};
use async_trait::async_trait;
use std::time::Duration;

/// Endpoint used when the saved config names none.
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8766/v1/audio/transcriptions";

/// Segments reach the provider as 16 kHz mono (see `TranscriptionProvider`).
const SAMPLE_RATE: u32 = 16_000;

/// One segment's whole round trip; a Swedish clip is transcribed twice by the router.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The endpoint URL from the saved config (`transcript_settings.model`): an
/// http(s) URL, or the default when empty.
pub fn parse_endpoint(endpoint: &str) -> Result<reqwest::Url, String> {
    let endpoint = match endpoint.trim() {
        "" => DEFAULT_ENDPOINT,
        endpoint => endpoint,
    };
    let url = reqwest::Url::parse(endpoint)
        .map_err(|e| format!("Transcription server URL '{}' is not valid: {}", endpoint, e))?;
    match url.scheme() {
        "http" | "https" => Ok(url),
        scheme => Err(format!(
            "Transcription server URL '{}' must use http or https, not '{}'",
            endpoint, scheme
        )),
    }
}

/// 16-bit PCM mono WAV of `samples`, clipped to [-1, 1].
pub fn encode_wav(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        wav.extend_from_slice(&value.to_le_bytes());
    }
    wav
}

/// The `language` form field: none when Meetily's language is automatic.
fn request_language(language: Option<&str>) -> Option<&str> {
    match language.map(str::trim) {
        None | Some("") | Some("auto") | Some("auto-translate") => None,
        Some(language) => Some(language),
    }
}

/// The transcript text of a reply, or why there is none.
fn parse_reply(status: reqwest::StatusCode, body: &str) -> Result<String, TranscriptionError> {
    let json = serde_json::from_str::<serde_json::Value>(body).ok();
    if !status.is_success() {
        let message = json
            .as_ref()
            .and_then(|json| json.pointer("/error/message"))
            .and_then(|message| message.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| body.chars().take(200).collect());
        return Err(TranscriptionError::EngineFailed(format!(
            "server answered {}: {}",
            status, message
        )));
    }
    json.as_ref()
        .and_then(|json| json.get("text"))
        .and_then(|text| text.as_str())
        .map(|text| text.trim().to_string())
        .ok_or_else(|| {
            TranscriptionError::EngineFailed(format!(
                "server reply has no \"text\" field: {}",
                body.chars().take(200).collect::<String>()
            ))
        })
}

pub struct OpenAiCompatibleProvider {
    client: reqwest::Client,
    endpoint: reqwest::Url,
}

impl OpenAiCompatibleProvider {
    pub fn new(endpoint: &str) -> Result<Self, String> {
        let endpoint = parse_endpoint(endpoint)?;
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("Could not create the HTTP client: {}", e))?;
        Ok(Self { client, endpoint })
    }
}

#[async_trait]
impl TranscriptionProvider for OpenAiCompatibleProvider {
    async fn transcribe(
        &self,
        audio: Vec<f32>,
        language: Option<String>,
        vocabulary: Option<&str>,
    ) -> std::result::Result<TranscriptResult, TranscriptionError> {
        let failed = |message: String| {
            TranscriptionError::EngineFailed(format!(
                "transcription server {}: {}",
                self.endpoint, message
            ))
        };
        let file = reqwest::multipart::Part::bytes(encode_wav(&audio, SAMPLE_RATE))
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|e| failed(e.to_string()))?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", file)
            .text("response_format", "json");
        if let Some(language) = request_language(language.as_deref()) {
            form = form.text("language", language.to_string());
        }
        if let Some(prompt) = vocabulary.map(str::trim).filter(|prompt| !prompt.is_empty()) {
            form = form.text("prompt", prompt.to_string());
        }

        let response = self
            .client
            .post(self.endpoint.clone())
            .multipart(form)
            .send()
            .await
            .map_err(|e| failed(format!("request failed: {}", e)))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| failed(format!("could not read the reply: {}", e)))?;
        let text = parse_reply(status, &body).map_err(|e| match e {
            TranscriptionError::EngineFailed(message) => failed(message),
            other => other,
        })?;
        Ok(TranscriptResult {
            text,
            confidence: None,
            is_partial: false,
        })
    }

    /// Nothing is loaded locally; whether the server answers shows per request.
    async fn is_model_loaded(&self) -> bool {
        true
    }

    async fn get_current_model(&self) -> Option<String> {
        Some(self.endpoint.to_string())
    }

    fn provider_name(&self) -> &'static str {
        "OpenAI-compatible server"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn u16_at(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    fn i16_at(bytes: &[u8], at: usize) -> i16 {
        i16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    #[test]
    fn wav_header_describes_16_bit_mono_pcm() {
        let wav = encode_wav(&[0.0; 3], 16_000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32_at(&wav, 4) as usize, wav.len() - 8);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32_at(&wav, 16), 16);
        assert_eq!(u16_at(&wav, 20), 1, "PCM");
        assert_eq!(u16_at(&wav, 22), 1, "mono");
        assert_eq!(u32_at(&wav, 24), 16_000);
        assert_eq!(u32_at(&wav, 28), 32_000, "byte rate");
        assert_eq!(u16_at(&wav, 32), 2, "block align");
        assert_eq!(u16_at(&wav, 34), 16, "bits per sample");
        assert_eq!(&wav[36..40], b"data");
    }

    #[test]
    fn wav_data_chunk_holds_two_bytes_per_sample() {
        let wav = encode_wav(&vec![0.25; 16_000], 16_000);
        assert_eq!(u32_at(&wav, 40), 32_000);
        assert_eq!(wav.len(), 44 + 32_000);
        // The length a reader derives from the header: one second.
        assert_eq!(u32_at(&wav, 40) / u32_at(&wav, 28), 1);
    }

    #[test]
    fn wav_samples_are_scaled_and_clipped() {
        let wav = encode_wav(&[0.0, 0.5, -0.5, 1.0, -1.0, 3.0, -3.0], 16_000);
        let samples: Vec<i16> = (0..7).map(|i| i16_at(&wav, 44 + 2 * i)).collect();
        assert_eq!(samples, vec![0, 16_384, -16_384, 32_767, -32_767, 32_767, -32_767]);
    }

    #[test]
    fn automatic_languages_send_no_language_field() {
        assert_eq!(request_language(None), None);
        assert_eq!(request_language(Some("")), None);
        assert_eq!(request_language(Some("auto")), None);
        assert_eq!(request_language(Some("auto-translate")), None);
        assert_eq!(request_language(Some("sv")), Some("sv"));
        assert_eq!(request_language(Some("en")), Some("en"));
    }

    #[test]
    fn endpoint_must_be_an_http_url() {
        assert_eq!(parse_endpoint(" ").unwrap().as_str(), DEFAULT_ENDPOINT);
        assert_eq!(
            parse_endpoint("http://localhost:9000/v1/audio/transcriptions").unwrap().as_str(),
            "http://localhost:9000/v1/audio/transcriptions"
        );
        assert!(parse_endpoint("parakeet-tdt-0.6b-v3-int8").is_err());
        assert!(parse_endpoint("ftp://127.0.0.1/x").is_err());
    }

    #[test]
    fn reply_text_is_trimmed() {
        let text = parse_reply(reqwest::StatusCode::OK, r#"{"text":" hej och hello "}"#).unwrap();
        assert_eq!(text, "hej och hello");
    }

    #[test]
    fn error_reply_names_status_and_server_message() {
        let err = parse_reply(
            reqwest::StatusCode::BAD_GATEWAY,
            r#"{"error":{"message":"transcription backend unavailable"}}"#,
        )
        .unwrap_err();
        let TranscriptionError::EngineFailed(message) = err else { panic!("{err:?}") };
        assert!(message.contains("502"), "{message}");
        assert!(message.contains("transcription backend unavailable"), "{message}");
    }

    #[test]
    fn success_reply_without_text_is_an_error() {
        for body in ["not json", r#"{"result":"hej"}"#] {
            let err = parse_reply(reqwest::StatusCode::OK, body).unwrap_err();
            assert!(matches!(err, TranscriptionError::EngineFailed(_)), "{body}: {err:?}");
        }
    }

    /// Accepts one HTTP request, answers it with `status` and `body`, and
    /// returns the raw request bytes.
    async fn serve_once(
        status: &'static str,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<Vec<u8>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/audio/transcriptions", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 8192];
            loop {
                let read = socket.read(&mut buffer).await.unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&request);
                let Some(header_end) = text.find("\r\n\r\n") else { continue };
                let headers = text[..header_end].to_ascii_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .map(|value| value.trim().parse::<usize>().unwrap());
                let complete = match length {
                    Some(length) => request.len() >= header_end + 4 + length,
                    None => text.ends_with("0\r\n\r\n"),
                };
                if complete {
                    break;
                }
            }
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
            request
        });
        (url, handle)
    }

    fn form_field(request: &str, name: &str) -> Option<String> {
        let marker = format!("name=\"{name}\"\r\n\r\n");
        let start = request.find(&marker)? + marker.len();
        let end = request[start..].find("\r\n")? + start;
        Some(request[start..end].to_string())
    }

    #[tokio::test]
    async fn transcribe_posts_wav_language_and_prompt() {
        let (url, server) = serve_once("200 OK", r#"{"text":"hej"}"#).await;
        let provider = OpenAiCompatibleProvider::new(&url).unwrap();
        let result = provider
            .transcribe(vec![0.1; 1600], Some("sv".into()), Some("Meetily, Klaffat"))
            .await
            .unwrap();
        assert_eq!(result.text, "hej");
        assert_eq!(result.confidence, None);
        assert!(!result.is_partial);

        let request = String::from_utf8_lossy(&server.await.unwrap()).into_owned();
        assert!(request.starts_with("POST /v1/audio/transcriptions "), "{request}");
        assert!(request.to_ascii_lowercase().contains("content-type: multipart/form-data"));
        assert_eq!(form_field(&request, "language").as_deref(), Some("sv"));
        assert_eq!(form_field(&request, "prompt").as_deref(), Some("Meetily, Klaffat"));
        assert_eq!(form_field(&request, "response_format").as_deref(), Some("json"));
        let file = request.find("name=\"file\"; filename=\"audio.wav\"").expect("file part");
        assert!(request[file..].contains("RIFF"), "file part carries the WAV");
    }

    #[tokio::test]
    async fn transcribe_lets_the_server_detect_auto_language() {
        let (url, server) = serve_once("200 OK", r#"{"text":""}"#).await;
        let provider = OpenAiCompatibleProvider::new(&url).unwrap();
        let result = provider.transcribe(vec![0.1; 1600], Some("auto".into()), None).await.unwrap();
        assert_eq!(result.text, "");

        let request = String::from_utf8_lossy(&server.await.unwrap()).into_owned();
        assert_eq!(form_field(&request, "language"), None);
        assert_eq!(form_field(&request, "prompt"), None);
    }

    #[tokio::test]
    async fn transcribe_reports_http_errors() {
        let (url, _server) = serve_once(
            "502 Bad Gateway",
            r#"{"error":{"message":"transcription backend unavailable"}}"#,
        )
        .await;
        let provider = OpenAiCompatibleProvider::new(&url).unwrap();
        let err = provider.transcribe(vec![0.1; 1600], None, None).await.unwrap_err();
        let TranscriptionError::EngineFailed(message) = err else { panic!("{err:?}") };
        assert!(message.contains("transcription backend unavailable"), "{message}");
    }

    #[tokio::test]
    async fn transcribe_reports_an_unreachable_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/audio/transcriptions", listener.local_addr().unwrap());
        drop(listener);
        let provider = OpenAiCompatibleProvider::new(&url).unwrap();
        let err = provider.transcribe(vec![0.1; 1600], None, None).await.unwrap_err();
        let TranscriptionError::EngineFailed(message) = err else { panic!("{err:?}") };
        assert!(message.contains(&url), "{message}");
    }

    #[tokio::test]
    async fn provider_is_ready_without_a_local_model() {
        let provider = OpenAiCompatibleProvider::new(DEFAULT_ENDPOINT).unwrap();
        assert!(provider.is_model_loaded().await);
        assert_eq!(provider.get_current_model().await.as_deref(), Some(DEFAULT_ENDPOINT));
    }

    /// The request format against the real local router: one second of a
    /// synthetic 440 Hz tone must come back as 200 with a `text` field.
    /// Run with `cargo test --lib openai_compatible -- --ignored`.
    #[tokio::test]
    #[ignore = "needs the local STT router on 127.0.0.1:8766"]
    async fn live_router_accepts_the_request() {
        let tone: Vec<f32> = (0..SAMPLE_RATE)
            .map(|i| 0.1 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / SAMPLE_RATE as f32).sin())
            .collect();
        let provider = OpenAiCompatibleProvider::new(DEFAULT_ENDPOINT).unwrap();
        let result = provider.transcribe(tone, Some("auto".into()), None).await;
        let result = result.expect("router answered 200 with a text field");
        eprintln!("live router text: {:?}", result.text);
    }
}
