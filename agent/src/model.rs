//! Calls to the machine that runs the model: HTTPS to a Manager whose certificate is pinned by fingerprint, or plain
//! HTTP to a loopback address when no fingerprint is given (the app never does that; tests do).
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Where a machine's Manager answers, and how to trust and authenticate it. The app resolves this (an SSH tunnel
/// included) and sends it with each request; the agent keeps none of it.
#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    /// Hex SHA-256 of the Manager's certificate.
    pub fingerprint: Option<String>,
    pub token: String,
}

impl Endpoint {
    pub fn url(&self, path: &str) -> String {
        let scheme = if self.fingerprint.is_some() { "https" } else { "http" };
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{scheme}://{host}:{}{path}", self.port)
    }

    fn key(&self) -> String {
        format!("{}:{}:{}", self.host, self.port, self.fingerprint.as_deref().unwrap_or(""))
    }
}

#[derive(Debug)]
struct Pin {
    fingerprint: String,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if hex::encode(Sha256::digest(end_entity.as_ref())).eq_ignore_ascii_case(&self.fingerprint) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the machine's certificate is not the one that was paired".into()))
        }
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(m, c, d, &self.algs)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// One HTTP/1.1 client per machine, kept for the next call.
#[derive(Default)]
pub struct Clients(Mutex<HashMap<String, reqwest::Client>>);

impl Clients {
    pub fn get(&self, ep: &Endpoint) -> Result<reqwest::Client, String> {
        let mut m = self.0.lock().unwrap();
        if let Some(c) = m.get(&ep.key()) {
            return Ok(c.clone());
        }
        basalt_common::fetch::install_tls_provider();
        let b = reqwest::Client::builder().http1_only().no_proxy().connect_timeout(Duration::from_secs(10));
        let c = match &ep.fingerprint {
            Some(fp) => {
                #[allow(deprecated)]
                let provider = Arc::new(rustls::crypto::ring::default_provider());
                let algs = provider.signature_verification_algorithms;
                let cfg = rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|e| e.to_string())?
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(Pin { fingerprint: fp.clone(), algs }))
                    .with_no_client_auth();
                b.use_preconfigured_tls(cfg)
            }
            None if matches!(ep.host.as_str(), "127.0.0.1" | "localhost" | "::1") => b,
            None => return Err(format!("{}: a machine off this computer needs its certificate fingerprint", ep.host)),
        }
        .build()
        .map_err(|e| e.to_string())?;
        m.insert(ep.key(), c.clone());
        Ok(c)
    }
}

/// The text of an error answer: the Manager's `{error}`, or OpenAI style `{error: {message}}` from the engine. The
/// engine's refusal of a prompt longer than the model's context reads as a pointer to the context setting.
pub fn error_text(status: u16, text: &str) -> String {
    if status == 413 {
        return basalt_common::attach::too_much().into();
    }
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        match &v["error"] {
            Value::String(s) => return s.clone(),
            e if e["message"].is_string() => return too_long(e["message"].as_str().unwrap_or("")),
            _ => {}
        }
    }
    let rest: String = text.chars().take(300).collect();
    if rest.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {rest}")
    }
}

/// The engine's "request exceeds the context window" in plain words, with its numbers; any other message as it is.
fn too_long(message: &str) -> String {
    if !message.starts_with("request exceeds the context window") {
        return message.to_string();
    }
    let after = |key: &str| -> Option<u64> {
        let at = message.find(key)? + key.len();
        message[at..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()
    };
    let grouped = |n: u64| {
        let d = n.to_string();
        d.chars().enumerate().fold(String::new(), |mut s, (i, c)| {
            if i > 0 && (d.len() - i).is_multiple_of(3) {
                s.push(',');
            }
            s.push(c);
            s
        })
    };
    let fix = "Raise the context in Model settings.";
    match (after("context ("), after("prompt (")) {
        (Some(ctx), Some(prompt)) => format!(
            "The model's context ({} tokens) is too small for this chat: its prompt takes {}. {fix}",
            grouped(ctx),
            grouped(prompt)
        ),
        _ => format!("The model's context is too small for this chat. {fix}"),
    }
}

/// The text of an error the engine reports inside a stream that has begun, `{message}` or a plain string: what became of
/// the reply, and the engine's reason.
pub fn stream_error(e: &Value, begun: bool) -> String {
    let message = e["message"].as_str().or(e.as_str()).map_or_else(|| e.to_string(), String::from);
    let plain = too_long(&message);
    if plain != message {
        return plain;
    }
    let reason = message.trim().trim_end_matches('.');
    format!("{}: {reason}.", if begun { "The reply was cut off" } else { "The engine could not answer" })
}

pub const CUT_OFF: &str =
    "The reply was cut off: the engine stopped or the connection to it closed. Retry once the engine runs again.";

/// Splits a byte stream into server-sent-event data payloads.
#[derive(Default)]
pub struct Sse {
    buf: String,
}

impl Sse {
    /// Feed text; answers the `data:` payloads of every frame it completed.
    pub fn feed(&mut self, piece: &str) -> Vec<String> {
        self.buf.push_str(piece);
        let mut out = Vec::new();
        while let Some((at, len)) =
            ["\r\n\r\n", "\n\n"].iter().filter_map(|s| self.buf.find(s).map(|a| (a, s.len()))).min()
        {
            let frame: String = self.buf.drain(..at + len).collect();
            if let Some(d) = Self::data(&frame) {
                out.push(d);
            }
        }
        out
    }

    /// What is left when the stream ends without a closing blank line.
    pub fn rest(&mut self) -> Option<String> {
        let f = std::mem::take(&mut self.buf);
        Self::data(&f)
    }

    fn data(frame: &str) -> Option<String> {
        let d = frame
            .lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .map(|l| l.strip_prefix(' ').unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n");
        (!d.is_empty()).then_some(d)
    }
}

/// One JSON request to the machine's Manager (or its engine through the proxy); the answer's JSON.
pub async fn request(
    clients: &Clients,
    ep: &Endpoint,
    method: reqwest::Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, String> {
    let c = clients.get(ep)?;
    let mut r = c.request(method, ep.url(path)).bearer_auth(&ep.token).timeout(Duration::from_secs(30));
    if let Some(b) = body {
        r = r.json(b);
    }
    let resp = r.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| e.to_string())?;
    if !status.is_success() {
        return Err(error_text(status.as_u16(), &text));
    }
    if text.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn frames_are_cut_at_blank_lines_in_either_line_ending() {
        let mut s = Sse::default();
        assert!(s.feed("data: {\"a\":1}\n").is_empty());
        assert_eq!(s.feed("\ndata:{\"b\":2}\r\n\r\ndata: [DO"), ["{\"a\":1}", "{\"b\":2}"]);
        assert_eq!(s.feed("NE]\n\n"), ["[DONE]"]);
        assert_eq!(s.rest(), None);
    }

    #[test]
    fn error_answers_read_both_shapes() {
        assert_eq!(error_text(400, r#"{"error":"no engine"}"#), "no engine");
        assert_eq!(error_text(500, r#"{"error":{"message":"bad"}}"#), "bad");
        assert_eq!(error_text(502, "boom"), "HTTP 502: boom");
        assert_eq!(
            error_text(413, r#"{"error":{"message":"the request body is larger than 256 MiB"}}"#),
            basalt_common::attach::too_much()
        );
        assert_eq!(error_text(504, ""), "HTTP 504");
    }

    #[test]
    fn a_prompt_longer_than_the_context_points_to_the_context_setting() {
        let engine = |m: &str| json!({"error": {"message": m, "type": "invalid_request_error"}}).to_string();
        let room = "request exceeds the context window: prompt (9211 tokens) leaves no room to answer in the context \
                    (8192); requests are never truncated";
        assert_eq!(
            error_text(400, &engine(room)),
            "The model's context (8,192 tokens) is too small for this chat: its prompt takes 9,211. Raise the context \
             in Model settings."
        );
        let pool = "request exceeds the context window: the KV pool has no room; requests are never truncated";
        assert_eq!(
            error_text(400, &engine(pool)),
            "The model's context is too small for this chat. Raise the context in Model settings."
        );
        assert_eq!(error_text(400, &engine("model not found")), "model not found");
    }
}
