// audio/transcription/openai_compatible_provider.rs
//
// Live transcription through an OpenAI-compatible HTTP endpoint
// (POST <url> with a multipart `file`, answered by JSON {"text": ...}), such as
// a local whisper router. Each speech segment is sent as a 16-bit PCM WAV.

use super::provider::{TranscriptionError, TranscriptionProvider, TranscriptResult};
use async_trait::async_trait;
use std::time::Duration;

/// The transcript config provider whose `model` is this server's URL.
pub const OPENAI_COMPATIBLE_PROVIDER: &str = "openaiCompatible";

/// Endpoint used when the saved config names none.
pub const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:8766/v1/audio/transcriptions";

/// Segments reach the provider as 16 kHz mono (see `TranscriptionProvider`).
const SAMPLE_RATE: u32 = 16_000;

/// One segment's whole round trip; a Swedish clip is transcribed twice by the router.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// The saved endpoint (`transcript_settings.model`) as a URL, the default when
/// empty. Parse errors name no part of the input: it may hold a credential.
fn parse_url(endpoint: &str) -> Result<reqwest::Url, String> {
    let endpoint = match endpoint.trim() {
        "" => DEFAULT_ENDPOINT,
        endpoint => endpoint,
    };
    reqwest::Url::parse(endpoint).map_err(|e| format!("Transcription server URL is not valid: {}", e))
}

/// Whether `url` names this computer: 127.0.0.0/8, ::1 or `localhost`.
fn is_loopback(url: &reqwest::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// The endpoint URL from the saved config (`transcript_settings.model`), or
/// the default when empty. Plain http only to this computer: each request
/// carries meeting audio and the vocabulary, which must not cross a network
/// unencrypted.
pub fn parse_endpoint(endpoint: &str) -> Result<reqwest::Url, String> {
    let url = parse_url(endpoint)?;
    match url.scheme() {
        "https" => Ok(url),
        "http" if is_loopback(&url) => Ok(url),
        "http" => Err(format!(
            "Transcription server URL '{}' must use https: plain http is only allowed for this \
             computer (localhost, 127.0.0.1 or ::1), because meeting audio would otherwise cross \
             the network unencrypted",
            redacted_endpoint(&url)
        )),
        scheme => Err(format!(
            "Transcription server URL '{}' must use http or https, not '{}'",
            redacted_endpoint(&url),
            scheme
        )),
    }
}

/// `scheme://host[:port]/path` of `url`, for logs and messages: the query,
/// fragment and userinfo can carry credentials and are left out.
pub fn redacted_endpoint(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{}://{}:{}{}", url.scheme(), host, port, url.path()),
        None => format!("{}://{}{}", url.scheme(), host, url.path()),
    }
}

/// `message` without the values of `url`'s query, as sent or decoded: a
/// server or proxy may quote the request URL in its error text.
fn without_query_values(message: &str, url: &reqwest::Url) -> String {
    let sent = url.query().unwrap_or_default().split('&').filter_map(|pair| pair.split_once('='));
    let decoded = url.query_pairs().map(|(_, value)| value.into_owned());
    sent.map(|(_, value)| value.to_string())
        .chain(decoded)
        .filter(|value| !value.is_empty())
        .fold(message.to_string(), |message, value| message.replace(&value, "<redacted>"))
}

/// A transcript config's `model` as it may appear in a log line: for the
/// transcription server (whose model is its URL) the redacted URL, for every
/// other provider the model name unchanged.
pub fn loggable_model(provider: &str, model: &str) -> String {
    if provider != OPENAI_COMPATIBLE_PROVIDER {
        return model.to_string();
    }
    parse_url(model)
        .map(|url| redacted_endpoint(&url))
        .unwrap_or_else(|_| "<invalid URL>".to_string())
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
        // A redirect would re-send the meeting audio elsewhere, with the
        // configured URL (and any token in its query) as the Referer.
        let mut client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none());
        // Plain http is allowed only to this computer; a system proxy would
        // carry that unencrypted audio off it. A remote https server still
        // goes through the proxy, which only tunnels the TLS stream.
        if is_loopback(&endpoint) {
            client = client.no_proxy();
        }
        let client = client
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
        // Not forwarded: the server detects each chunk's language, which is
        // what makes per-chunk sv/en routing work. Meetily's setting defaults
        // to the OS locale and would pin every chunk to one language.
        _language: Option<String>,
        vocabulary: Option<&str>,
    ) -> std::result::Result<TranscriptResult, TranscriptionError> {
        let failed = |message: String| {
            TranscriptionError::EngineFailed(format!(
                "transcription server {}: {}",
                redacted_endpoint(&self.endpoint),
                message
            ))
        };
        let file = reqwest::multipart::Part::bytes(encode_wav(&audio, SAMPLE_RATE))
            .file_name("audio.wav")
            .mime_str("audio/wav")
            .map_err(|e| failed(e.to_string()))?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", file)
            .text("response_format", "json");
        if let Some(prompt) = vocabulary.map(str::trim).filter(|prompt| !prompt.is_empty()) {
            form = form.text("prompt", prompt.to_string());
        }

        let response = self
            .client
            .post(self.endpoint.clone())
            .multipart(form)
            .send()
            .await
            // reqwest's own message names the whole URL, query included.
            .map_err(|e| failed(format!("request failed: {}", e.without_url())))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|e| failed(format!("could not read the reply: {}", e.without_url())))?;
        let text = parse_reply(status, &body).map_err(|e| match e {
            TranscriptionError::EngineFailed(message) => failed(without_query_values(&message, &self.endpoint)),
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

    /// The server's URL without credentials: callers log this name.
    async fn get_current_model(&self) -> Option<String> {
        Some(redacted_endpoint(&self.endpoint))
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
    fn plain_http_is_accepted_for_loopback_hosts() {
        for url in [
            "http://127.0.0.1:8766/v1/audio/transcriptions",
            "http://127.1.2.3/v1/audio/transcriptions",
            "http://[::1]:9000/v1/audio/transcriptions",
            "http://localhost/v1/audio/transcriptions",
            "http://LocalHost:9000/v1/audio/transcriptions",
        ] {
            assert!(parse_endpoint(url).is_ok(), "{url}: {:?}", parse_endpoint(url));
        }
    }

    #[test]
    fn plain_http_to_another_host_needs_https() {
        for url in [
            "http://192.168.1.10:8766/v1/audio/transcriptions",
            "http://stt.example/v1/audio/transcriptions",
            "http://localhost.stt.example/v1/audio/transcriptions",
            "http://[2001:db8::1]/v1/audio/transcriptions",
        ] {
            let err = parse_endpoint(url).unwrap_err();
            assert!(err.contains("https"), "{url}: {err}");
            assert!(err.contains("unencrypted"), "says why: {err}");
        }
        assert!(parse_endpoint("https://stt.example/v1/audio/transcriptions").is_ok());
        assert!(parse_endpoint("https://192.168.1.10:8766/v1/audio/transcriptions").is_ok());
    }

    #[test]
    fn redacted_endpoint_keeps_only_scheme_host_port_and_path() {
        let url = reqwest::Url::parse(
            "https://user:pa55word@stt.example:8443/v1/audio/transcriptions?token=s3cret#frag",
        )
        .unwrap();
        assert_eq!(redacted_endpoint(&url), "https://stt.example:8443/v1/audio/transcriptions");
        let ipv6 = reqwest::Url::parse("http://[::1]:9000/v1?key=s3cret").unwrap();
        assert_eq!(redacted_endpoint(&ipv6), "http://[::1]:9000/v1");
    }

    #[test]
    fn loggable_model_redacts_only_the_server_url() {
        let secret = "https://user:pa55word@stt.example/v1/audio/transcriptions?token=s3cret";
        assert_eq!(
            loggable_model("openaiCompatible", secret),
            "https://stt.example/v1/audio/transcriptions"
        );
        // Not yet usable (plain http to another host), but still never logged whole.
        assert_eq!(
            loggable_model("openaiCompatible", "http://10.0.0.5/v1?token=s3cret"),
            "http://10.0.0.5/v1"
        );
        assert_eq!(loggable_model("openaiCompatible", ""), DEFAULT_ENDPOINT);
        let unparseable = loggable_model("openaiCompatible", "s3cret token");
        assert!(!unparseable.contains("s3cret"), "{unparseable}");
        assert_eq!(loggable_model("parakeet", "parakeet-tdt-0.6b-v3-int8"), "parakeet-tdt-0.6b-v3-int8");
    }

    #[test]
    fn endpoint_errors_never_echo_query_or_userinfo() {
        for url in [
            "http://user:pa55word@10.0.0.5/v1?token=s3cret",
            "ftp://user:pa55word@127.0.0.1/x?token=s3cret",
            "http://user:pa55word@[::1/x?token=s3cret",
        ] {
            let err = parse_endpoint(url).unwrap_err();
            assert!(!err.contains("s3cret") && !err.contains("pa55word"), "{err}");
        }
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
        serve_once_with(status, String::new(), body).await
    }

    /// `serve_once` whose reply also carries `headers` (each ending in CRLF).
    async fn serve_once_with(
        status: &'static str,
        headers: String,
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
                "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
    async fn transcribe_posts_wav_and_prompt_but_never_a_language() {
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
        // The server detects the language per chunk (the point of routing
        // mixed sv/en speech); Meetily's own setting is not forwarded.
        assert_eq!(form_field(&request, "language"), None);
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
    async fn transcribe_errors_never_carry_the_query_string() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let url = format!("http://user:pa55word@{address}/v1/audio/transcriptions?token=s3cret");
        let provider = OpenAiCompatibleProvider::new(&url).unwrap();
        let err = provider.transcribe(vec![0.1; 1600], None, None).await.unwrap_err();
        let TranscriptionError::EngineFailed(message) = err else { panic!("{err:?}") };
        assert!(message.contains(&format!("http://{address}/v1/audio/transcriptions")), "{message}");
        assert!(!message.contains("s3cret") && !message.contains("pa55word"), "{message}");
    }

    #[tokio::test]
    async fn error_replies_quoting_the_request_url_never_carry_its_query_values() {
        // A server or proxy that quotes the request URI in its error text.
        let (url, _server) = serve_once(
            "403 Forbidden",
            r#"{"error":{"message":"denied: POST /v1/audio/transcriptions?token=s3cr%2Bt&org=acme (decoded s3cr+t)"}}"#,
        )
        .await;
        let provider = OpenAiCompatibleProvider::new(&format!("{url}?token=s3cr%2Bt&org=acme")).unwrap();
        let err = provider.transcribe(vec![0.1; 1600], None, None).await.unwrap_err();
        let TranscriptionError::EngineFailed(message) = err else { panic!("{err:?}") };
        assert!(message.contains("403") && message.contains("denied: POST"), "{message}");
        for value in ["s3cr%2Bt", "s3cr+t", "acme"] {
            assert!(!message.contains(value), "{value} in {message}");
        }
    }

    #[tokio::test]
    async fn transcribe_never_follows_a_redirect() {
        // A redirect would re-send the request elsewhere, the original URL
        // (query token included) in its Referer.
        let elsewhere = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let location = format!("Location: http://{}/elsewhere\r\n", elsewhere.local_addr().unwrap());
        let (url, _server) = serve_once_with("303 See Other", location, "").await;
        let provider = OpenAiCompatibleProvider::new(&format!("{url}?token=s3cret")).unwrap();
        let err = provider.transcribe(vec![0.1; 1600], None, None).await.unwrap_err();
        let TranscriptionError::EngineFailed(message) = err else { panic!("{err:?}") };
        assert!(message.contains("303"), "{message}");
        let followed = tokio::time::timeout(Duration::from_millis(300), elsewhere.accept()).await;
        assert!(followed.is_err(), "the redirect target was contacted");
    }

    /// Run by `loopback_requests_bypass_the_system_proxy` in a child process
    /// whose HTTP_PROXY names a port nothing listens on.
    #[tokio::test]
    #[ignore = "run by loopback_requests_bypass_the_system_proxy"]
    async fn loopback_request_under_a_dead_system_proxy() {
        let (url, server) = serve_once("200 OK", r#"{"text":"hej"}"#).await;
        let provider = OpenAiCompatibleProvider::new(&url).unwrap();
        let result = provider.transcribe(vec![0.1; 1600], None, None).await;
        assert_eq!(result.expect("sent straight to the loopback server").text, "hej");
        server.await.unwrap();
    }

    /// Meeting audio to the loopback server is plain http: a system proxy
    /// must never carry it. reqwest reads the proxy variables once per
    /// process, so the request runs in a child test process.
    #[test]
    fn loopback_requests_bypass_the_system_proxy() {
        let dead = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = format!("http://{}", dead.local_addr().unwrap());
        drop(dead);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args([
            "--exact",
            "audio::transcription::openai_compatible_provider::tests::loopback_request_under_a_dead_system_proxy",
            "--ignored",
            "--nocapture",
        ]);
        for name in ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy"] {
            child.env_remove(name);
        }
        let output = child.env("HTTP_PROXY", &proxy).env("http_proxy", &proxy).output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}{}", String::from_utf8_lossy(&output.stderr));
        assert!(stdout.contains("1 passed"), "the child ran no test: {stdout}");
    }

    #[tokio::test]
    async fn provider_is_ready_without_a_local_model() {
        let provider = OpenAiCompatibleProvider::new(DEFAULT_ENDPOINT).unwrap();
        assert!(provider.is_model_loaded().await);
        assert_eq!(provider.get_current_model().await.as_deref(), Some(DEFAULT_ENDPOINT));
    }

    #[tokio::test]
    async fn current_model_names_the_server_without_secrets() {
        let provider =
            OpenAiCompatibleProvider::new("https://user:pa55word@stt.example/v1/audio/transcriptions?token=s3cret")
                .unwrap();
        assert_eq!(
            provider.get_current_model().await.as_deref(),
            Some("https://stt.example/v1/audio/transcriptions")
        );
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
