//! A celestia-core JSON-RPC client (`rpc/client/http`, the calls the
//! application's query services make through `clientCtx.Client`) and the
//! conversion of its CometBFT JSON (`cmtjson`) results to protobuf.
//!
//! The node configures the RPC address (Go: `config.toml` `[rpc] laddr`);
//! without one every call fails like Go's offline client context.

use std::io::{Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::sync::RwLock;
use std::time::Duration;

use base64::Engine as _;
use celestia_proto::celestia_core_proto::tendermint::{types as tpb, version as vpb};
use protobuf_wkt::Timestamp;
use serde_json::{Map, Value, json};

static RPC_ADDRESS: RwLock<Option<String>> = RwLock::new(None);

const TIMEOUT: Duration = Duration::from_secs(30);

/// Go `DefaultMaxResponseBodyBytes`: the largest response body the client
/// reads. It fits a max-size 128 MiB block after JSON encoding.
pub const RESPONSE_BODY_BYTES_MAX: usize = 512 * 1024 * 1024;

/// Go `http.Transport` default `MaxResponseHeaderBytes` (10 MiB): the room
/// left for the status line and headers on top of the body limit.
const RESPONSE_HEADER_BYTES_MAX: usize = 10 << 20;

/// Sets the celestia-core RPC address (`tcp://host:port`,
/// `http://host:port` or `https://host[:port]`); `None` makes every call
/// fail.
pub fn set_rpc_address(addr: Option<String>) {
    if let Ok(mut a) = RPC_ADDRESS.write() {
        *a = addr;
    }
}

/// The configured RPC address.
#[must_use]
pub fn rpc_address() -> Option<String> {
    RPC_ADDRESS.read().ok().and_then(|a| a.clone())
}

/// A JSON-RPC client bound to the configured address.
#[derive(Debug, Clone)]
pub struct Client {
    url: String,
    host_port: String,
    https: bool,
    response_body_bytes_max: usize,
}

/// `clientCtx.GetNode()`.
pub fn client() -> Result<Client, String> {
    let addr = rpc_address().ok_or("no RPC client is defined in offline mode")?;
    Ok(client_for(&addr))
}

/// A client for `addr` (`tcp://`, `http://` or `https://`).
#[must_use]
pub fn client_for(addr: &str) -> Client {
    let rest = addr
        .split_once("://")
        .map_or(addr, |(_, r)| r)
        .trim_end_matches('/')
        .to_owned();
    let https = addr.starts_with("https://");
    Client {
        url: format!("{}://{rest}", if https { "https" } else { "http" }),
        host_port: rest,
        https,
        response_body_bytes_max: RESPONSE_BODY_BYTES_MAX,
    }
}

fn http_status_text(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        _ => "",
    }
}

impl Client {
    /// Go `Client.SetMaxResponseBodyBytes`.
    #[must_use]
    pub fn with_response_body_bytes_max(mut self, response_body_bytes_max: usize) -> Self {
        self.response_body_bytes_max = response_body_bytes_max;
        self
    }

    /// `Client.Call`: the `result` of `method` or Go's error text.
    pub fn call(&self, method: &str, params: Map<String, Value>) -> Result<Value, String> {
        let body =
            json!({"jsonrpc": "2.0", "id": 0, "method": method, "params": params}).to_string();
        let post_failed = |e: String| format!("post failed: Post \"{}\": {e}", self.url);
        let body_bytes_max = self.response_body_bytes_max;
        let response = if self.https {
            curl_post(&self.url, body.as_bytes(), body_bytes_max).map_err(post_failed)?
        } else {
            self.http_post(&body, body_bytes_max).map_err(post_failed)?
        };
        let HttpResponse {
            status,
            proto,
            body,
            exceeded,
        } = response;
        let prefix = format!(
            "error in json rpc client, with http response metadata: (Status: {status} {}, Protocol {proto})",
            http_status_text(status)
        );
        // Go `readResponseBody`.
        if exceeded {
            return Err(format!(
                "{prefix}. Failed to read response body: response body exceeds maximum of {} bytes",
                self.response_body_bytes_max
            ));
        }
        let v: Value = serde_json::from_slice(&body)
            .map_err(|e| format!("{prefix}. error unmarshalling: {e}"))?;
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            let message = err.get("message").and_then(Value::as_str).unwrap_or("");
            let data = err.get("data").and_then(Value::as_str).unwrap_or("");
            return Err(if data.is_empty() {
                format!("{prefix}. RPC error {code} - {message}")
            } else {
                format!("{prefix}. RPC error {code} - {message}: {data}")
            });
        }
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Plain HTTP/1.1 POST over a TCP stream: the response, with at most
    /// `body_bytes_max` body bytes read.
    fn http_post(&self, body: &str, body_bytes_max: usize) -> Result<HttpResponse, String> {
        let addr = self
            .host_port
            .to_socket_addrs()
            .map_err(|e| format!("dial tcp: lookup {}: {e}", self.host_port))?
            .next()
            .ok_or_else(|| format!("dial tcp: lookup {}", self.host_port))?;
        let mut s = TcpStream::connect_timeout(&addr, TIMEOUT).map_err(|e| {
            let reason = match e.kind() {
                std::io::ErrorKind::ConnectionRefused => "connection refused".to_owned(),
                std::io::ErrorKind::TimedOut => "i/o timeout".to_owned(),
                _ => e.to_string(),
            };
            format!("dial tcp {addr}: connect: {reason}")
        })?;
        s.set_read_timeout(Some(TIMEOUT)).ok();
        s.set_write_timeout(Some(TIMEOUT)).ok();
        let req = format!(
            "POST / HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.host_port,
            body.len()
        );
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        read_http(s, Chunks::Framed, body_bytes_max)
    }
}

/// An HTTP/1.1 response read under the body limit.
#[derive(Debug)]
struct HttpResponse {
    status: u16,
    proto: String,
    /// The decoded body, at most the body limit.
    body: Vec<u8>,
    /// The decoded body is longer than the limit (Go `readResponseBody`).
    exceeded: bool,
}

/// Reads one line, at most `bytes_max` bytes, into `line`.
fn read_line(
    reader: &mut impl std::io::BufRead,
    bytes_max: usize,
    line: &mut Vec<u8>,
) -> Result<usize, String> {
    use std::io::BufRead as _;
    let limit = u64::try_from(bytes_max).unwrap_or(u64::MAX);
    reader
        .take(limit)
        .read_until(b'\n', line)
        .map_err(|e| e.to_string())
}

/// Whether a response body still carries its chunked transfer framing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Chunks {
    /// The body is as the server sent it: decode a chunked body.
    Framed,
    /// The body was decoded already, as `curl` writes it, even when the
    /// headers still say `Transfer-Encoding: chunked`.
    Decoded,
}

/// Reads an HTTP/1.1 response: the status line and headers (at most Go's
/// 10 MiB), then the body, de-chunked when `chunks` is `Framed`, with at
/// most `body_bytes_max` decoded bytes. Chunk framing does not count
/// against the limit.
fn read_http(
    reader: impl std::io::Read,
    chunks: Chunks,
    body_bytes_max: usize,
) -> Result<HttpResponse, String> {
    let mut reader = std::io::BufReader::new(reader);
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let left = RESPONSE_HEADER_BYTES_MAX.saturating_sub(head.len());
        if left == 0 || read_line(&mut reader, left, &mut head)? == 0 {
            return Err("malformed HTTP response".to_owned());
        }
    }
    let head = String::from_utf8_lossy(&head).to_string();
    let mut first = head.lines().next().unwrap_or_default().split_whitespace();
    let proto = first.next().unwrap_or("HTTP/1.1").to_owned();
    let status: u16 = first.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let chunked = chunks == Chunks::Framed
        && head
            .to_ascii_lowercase()
            .contains("transfer-encoding: chunked");
    let mut body = Vec::new();
    let mut exceeded = false;
    if chunked {
        loop {
            let mut size_line = Vec::new();
            if read_line(&mut reader, 4096, &mut size_line)? == 0 {
                break;
            }
            let size = usize::from_str_radix(String::from_utf8_lossy(&size_line).trim(), 16)
                .map_err(|e| e.to_string())?;
            if size == 0 {
                break;
            }
            if size > body_bytes_max.saturating_sub(body.len()) {
                exceeded = true;
                break;
            }
            let wanted = u64::try_from(size).unwrap_or(u64::MAX);
            let read = (&mut reader)
                .take(wanted)
                .read_to_end(&mut body)
                .map_err(|e| e.to_string())?;
            if read < size {
                break;
            }
            // The CRLF after the chunk data.
            let mut end = Vec::new();
            read_line(&mut reader, 2, &mut end)?;
        }
    } else {
        let limit = u64::try_from(body_bytes_max).unwrap_or(u64::MAX);
        reader
            .take(limit.saturating_add(1))
            .read_to_end(&mut body)
            .map_err(|e| e.to_string())?;
        exceeded = body.len() > body_bytes_max;
        body.truncate(body_bytes_max);
    }
    Ok(HttpResponse {
        status,
        proto,
        body,
        exceeded,
    })
}

/// HTTPS POST through the system `curl` (TLS, `HTTPS_PROXY` and CA
/// settings from the environment, like the node's RPC follower): the raw
/// response, proxy CONNECT headers suppressed, with at most
/// `body_bytes_max` body bytes read.
fn curl_post(url: &str, body: &[u8], body_bytes_max: usize) -> Result<HttpResponse, String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "--http1.1",
            "--include",
            "--suppress-connect-headers",
        ])
        .arg("--compressed")
        .args(["--max-time", &TIMEOUT.as_secs().to_string()])
        .args([
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("run curl: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body).map_err(|e| e.to_string())?;
    }
    let read = match child.stdout.take() {
        Some(stdout) => read_http(stdout, Chunks::Decoded, body_bytes_max),
        None => Err("curl has no stdout".to_owned()),
    };
    let exceeded = matches!(&read, Ok(response) if response.exceeded);
    if exceeded || read.is_err() {
        // Stop a transfer that is over the limit or failed to read.
        // `kill` fails only when curl has already exited.
        let _killed = child.kill();
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !exceeded && !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    read
}

// ---------------------------------------------------------------------------
// cmtjson → protobuf.

/// A JSON conversion failure (Go: `error unmarshalling result`).
fn bad(what: &str) -> String {
    format!("error unmarshalling result: invalid {what}")
}

/// `int64` field encoded as a string (or number).
pub fn int(v: &Value) -> Result<i64, String> {
    match v {
        Value::String(s) => s.parse().map_err(|_| bad("integer")),
        Value::Number(n) => n.as_i64().ok_or_else(|| bad("integer")),
        Value::Null => Ok(0),
        _ => Err(bad("integer")),
    }
}

/// `uint64` field.
pub fn uint(v: &Value) -> Result<u64, String> {
    match v {
        Value::String(s) => s.parse().map_err(|_| bad("integer")),
        Value::Number(n) => n.as_u64().ok_or_else(|| bad("integer")),
        Value::Null => Ok(0),
        _ => Err(bad("integer")),
    }
}

/// Upper-case hex bytes (`HexBytes`).
pub fn hex_bytes(v: &Value) -> Result<Vec<u8>, String> {
    let s = v.as_str().unwrap_or_default();
    if !s.len().is_multiple_of(2) {
        return Err(bad("hex"));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| bad("hex")))
        .collect()
}

/// Base64 bytes (`[]byte`).
pub fn b64(v: &Value) -> Result<Vec<u8>, String> {
    match v {
        Value::Null => Ok(Vec::new()),
        Value::String(s) => base64::engine::general_purpose::STANDARD
            .decode(s)
            .map_err(|_| bad("base64")),
        _ => Err(bad("base64")),
    }
}

/// Base64 encoding of request bytes.
#[must_use]
pub fn to_b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn str_of(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_owned()
}

/// Days since the epoch of a civil date (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// RFC 3339 time (`time.Time` JSON).
#[expect(
    clippy::many_single_char_names,
    reason = "year, month, day and time parts of RFC 3339 read best as short names"
)]
pub fn time(v: &Value) -> Result<Timestamp, String> {
    let s = v.as_str().ok_or_else(|| bad("time"))?;
    let b = s.as_bytes();
    let num = |a: usize, n: usize| -> Result<i64, String> {
        s.get(a..a + n)
            .and_then(|x| x.parse().ok())
            .ok_or_else(|| bad("time"))
    };
    if b.len() < 20 {
        return Err(bad("time"));
    }
    let (y, mo, d, h, mi, se) = (
        num(0, 4)?,
        num(5, 2)?,
        num(8, 2)?,
        num(11, 2)?,
        num(14, 2)?,
        num(17, 2)?,
    );
    let mut i = 19;
    let mut nanos = 0i64;
    if b.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let frac = &s[start..i];
        let mut digits = frac.to_owned();
        digits.truncate(9);
        while digits.len() < 9 {
            digits.push('0');
        }
        nanos = digits.parse().map_err(|_| bad("time"))?;
    }
    let mut offset = 0i64;
    match b.get(i) {
        Some(b'Z' | b'z') => {}
        Some(c @ (b'+' | b'-')) => {
            let oh = num(i + 1, 2)?;
            let om = num(i + 4, 2)?;
            offset = (oh * 3600 + om * 60) * if *c == b'-' { -1 } else { 1 };
        }
        _ => return Err(bad("time")),
    }
    let secs = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset;
    Ok(Timestamp {
        seconds: secs,
        nanos: i32::try_from(nanos).unwrap_or_default(),
    })
}

/// `BlockID`.
pub fn block_id(v: &Value) -> Result<tpb::BlockId, String> {
    Ok(tpb::BlockId {
        hash: hex_bytes(&v["hash"])?,
        part_set_header: Some(tpb::PartSetHeader {
            total: u32::try_from(uint(&v["parts"]["total"])?).unwrap_or(u32::MAX),
            hash: hex_bytes(&v["parts"]["hash"])?,
        }),
    })
}

/// `Header`.
pub fn header(v: &Value) -> Result<tpb::Header, String> {
    Ok(tpb::Header {
        version: Some(vpb::Consensus {
            block: uint(&v["version"]["block"])?,
            app: uint(&v["version"]["app"])?,
        }),
        chain_id: str_of(&v["chain_id"]),
        height: int(&v["height"])?,
        time: Some(time(&v["time"])?),
        last_block_id: Some(block_id(&v["last_block_id"])?),
        last_commit_hash: hex_bytes(&v["last_commit_hash"])?,
        data_hash: hex_bytes(&v["data_hash"])?,
        validators_hash: hex_bytes(&v["validators_hash"])?,
        next_validators_hash: hex_bytes(&v["next_validators_hash"])?,
        consensus_hash: hex_bytes(&v["consensus_hash"])?,
        app_hash: hex_bytes(&v["app_hash"])?,
        last_results_hash: hex_bytes(&v["last_results_hash"])?,
        evidence_hash: hex_bytes(&v["evidence_hash"])?,
        proposer_address: hex_bytes(&v["proposer_address"])?,
    })
}

/// `Commit`.
pub fn commit(v: &Value) -> Result<tpb::Commit, String> {
    let sigs = v["signatures"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|s| {
            Ok(tpb::CommitSig {
                block_id_flag: i32::try_from(int(&s["block_id_flag"])?).unwrap_or_default(),
                validator_address: hex_bytes(&s["validator_address"])?,
                timestamp: Some(time(&s["timestamp"])?),
                signature: b64(&s["signature"])?,
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(tpb::Commit {
        height: int(&v["height"])?,
        round: i32::try_from(int(&v["round"])?).unwrap_or_default(),
        block_id: Some(block_id(&v["block_id"])?),
        signatures: sigs,
    })
}

fn vote(v: &Value) -> Result<tpb::Vote, String> {
    Ok(tpb::Vote {
        r#type: i32::try_from(int(&v["type"])?).unwrap_or_default(),
        height: int(&v["height"])?,
        round: i32::try_from(int(&v["round"])?).unwrap_or_default(),
        block_id: Some(block_id(&v["block_id"])?),
        timestamp: Some(time(&v["timestamp"])?),
        validator_address: hex_bytes(&v["validator_address"])?,
        validator_index: i32::try_from(int(&v["validator_index"])?).unwrap_or_default(),
        signature: b64(&v["signature"])?,
        extension: b64(&v["extension"])?,
        extension_signature: b64(&v["extension_signature"])?,
    })
}

fn evidence(v: &Value) -> Result<tpb::Evidence, String> {
    match v["type"].as_str() {
        Some("tendermint/DuplicateVoteEvidence") => {
            let e = &v["value"];
            Ok(tpb::Evidence {
                sum: Some(tpb::evidence::Sum::DuplicateVoteEvidence(
                    tpb::DuplicateVoteEvidence {
                        vote_a: Some(vote(&e["vote_a"])?),
                        vote_b: Some(vote(&e["vote_b"])?),
                        total_voting_power: int(&e["TotalVotingPower"])?,
                        validator_power: int(&e["ValidatorPower"])?,
                        timestamp: Some(time(&e["Timestamp"])?),
                    },
                )),
            })
        }
        _ => Err(bad("evidence")),
    }
}

/// `Block` (`ResultBlock.Block.ToProto()`).
pub fn block(v: &Value) -> Result<tpb::Block, String> {
    let txs = v["data"]["txs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(b64)
        .collect::<Result<_, _>>()?;
    let ev = v["evidence"]["evidence"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(evidence)
        .collect::<Result<_, _>>()?;
    Ok(tpb::Block {
        header: Some(header(&v["header"])?),
        data: Some(tpb::Data {
            txs,
            square_size: uint(&v["data"]["square_size"])?,
            hash: hex_bytes(&v["data"]["hash"])?,
        }),
        evidence: Some(tpb::EvidenceList { evidence: ev }),
        last_commit: if v["last_commit"].is_null() {
            None
        } else {
            Some(commit(&v["last_commit"])?)
        },
    })
}

/// A `/block` result: block id and block.
pub fn result_block(v: &Value) -> Result<(tpb::BlockId, tpb::Block), String> {
    Ok((block_id(&v["block_id"])?, block(&v["block"])?))
}

/// `int64` request parameter (cmtjson: a string).
#[must_use]
pub fn int_param(v: i64) -> Value {
    Value::String(v.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 3339 times parse with nanoseconds and with a UTC offset.
    #[test]
    fn rfc3339() -> Result<(), String> {
        let t = time(&json!("2026-10-14T08:22:44.892553519Z"))?;
        assert_eq!(
            sdk::time::format_rfc3339_nano(&t),
            "2026-10-14T08:22:44.892553519Z"
        );
        let t = time(&json!("1970-01-01T00:00:01+01:00"))?;
        assert_eq!(t.seconds, 1 - 3600);
        Ok(())
    }

    /// `https://` node addresses select TLS, `tcp://` ones plain HTTP, and an
    /// HTTP/1.1 error response is read with its status and JSON body.
    #[test]
    fn https_nodes() -> Result<(), String> {
        let c = client_for("https://rpc.example.org:443/");
        assert!(c.https);
        assert_eq!(c.url, "https://rpc.example.org:443");
        let c = client_for("tcp://localhost:26657");
        assert!(!c.https);
        assert_eq!(c.url, "http://localhost:26657");
        // What `curl --include --http1.1` prints (CONNECT headers suppressed).
        let raw = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":0,\"error\":{\"code\":-32603,\"message\":\"Internal error\"}}";
        let response = read_http(&raw[..], Chunks::Framed, usize::MAX)?;
        assert_eq!(
            (response.status, response.proto.as_str()),
            (500, "HTTP/1.1")
        );
        assert!(serde_json::from_slice::<Value>(&response.body).is_ok());
        Ok(())
    }

    /// A live call over HTTPS (needs network access; run with `--ignored`).
    #[test]
    #[ignore = "needs network access to a public RPC server"]
    fn https_live_status() -> Result<(), String> {
        let v = client_for("https://rpc.celestia-mocha.com").call("status", Map::new())?;
        assert_eq!(v["node_info"]["network"], "mocha-5");
        Ok(())
    }

    /// Serves one connection: reads the request, then writes `head` and
    /// `body_bytes` bytes of `fill`. Returns the `tcp://` address.
    fn serve_once(head: &'static str, fill: u8, body_bytes: usize) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string());
        let listener = listener.unwrap_or_else(|e| panic!("bind: {e}"));
        let addr = listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0_u8; 4096];
            // The request fits one read; its content does not matter.
            let _request_bytes = stream.read(&mut request);
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            let chunk = vec![fill; 64 * 1024];
            let mut left = body_bytes;
            while left > 0 {
                let now = left.min(chunk.len());
                if stream.write_all(&chunk[..now]).is_err() {
                    return;
                }
                left -= now;
            }
        });
        format!("tcp://{addr}")
    }

    const OK_BODY: &str = r#"{"jsonrpc":"2.0","id":0,"result":"ok"}"#;

    /// Serves one connection: reads the request, then writes `response`.
    fn serve_raw(response: Vec<u8>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0");
        let listener = listener.unwrap_or_else(|e| panic!("bind: {e}"));
        let addr = listener
            .local_addr()
            .map(|a| a.to_string())
            .unwrap_or_default();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0_u8; 4096];
            // The request fits one read; its content does not matter.
            let _request_bytes = stream.read(&mut request);
            // The client may stop reading; the test checks its result.
            let _written = stream.write_all(&response);
        });
        format!("tcp://{addr}")
    }

    /// A chunked response whose decoded body is `body`, one byte per chunk.
    fn one_byte_chunks(body: &[u8]) -> Vec<u8> {
        let mut raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for byte in body {
            raw.extend_from_slice(b"1\r\n");
            raw.push(*byte);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        raw
    }

    // Go applies the limit to the decoded body, so chunk framing does not
    // count against it.
    #[test]
    fn the_limit_applies_to_the_decoded_chunked_body() {
        let body_bytes = 2 << 20;
        let mut body = vec![b' '; body_bytes - OK_BODY.len()];
        body.extend_from_slice(OK_BODY.as_bytes());
        let raw = one_byte_chunks(&body);
        assert!(raw.len() > body_bytes + RESPONSE_HEADER_BYTES_MAX);
        let result = client_for(&serve_raw(raw))
            .with_response_body_bytes_max(body_bytes)
            .call("status", Map::new());
        assert_eq!(result, Ok(json!("ok")));
        body.insert(0, b' ');
        let result = client_for(&serve_raw(one_byte_chunks(&body)))
            .with_response_body_bytes_max(body_bytes)
            .call("status", Map::new());
        let error = result.err().unwrap_or_default();
        assert!(
            error.ends_with("response body exceeds maximum of 2097152 bytes"),
            "{error}"
        );
    }

    // Go `TestClientMaxResponseBodyBytes`.
    #[test]
    fn a_response_over_the_limit_is_an_error() {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n";
        let ok = format!("{head}{OK_BODY}");
        let ok: &'static str = Box::leak(ok.into_boxed_str());
        let result = client_for(&serve_once(ok, b' ', 0)).call("status", Map::new());
        assert_eq!(result, Ok(json!("ok")));
        let result = client_for(&serve_once(ok, b' ', 0))
            .with_response_body_bytes_max(10)
            .call("status", Map::new());
        let error = result.err().unwrap_or_default();
        assert!(
            error.ends_with(
                "Failed to read response body: response body exceeds maximum of 10 bytes"
            ),
            "{error}"
        );
        assert!(error.starts_with("error in json rpc client"), "{error}");
    }

    // A server that sends more than the limit is cut off at the limit.
    #[test]
    fn a_large_response_stops_at_the_limit() {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n";
        let addr = serve_once(head, b' ', 64 << 20);
        let result = client_for(&addr)
            .with_response_body_bytes_max(1 << 20)
            .call("status", Map::new());
        let error = result.err().unwrap_or_default();
        assert!(
            error.ends_with("response body exceeds maximum of 1048576 bytes"),
            "{error}"
        );
    }

    // The HTTPS path reads curl's output under the same limit.
    #[test]
    fn curl_output_stops_at_the_limit() {
        let head = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n";
        let addr = serve_once(head, b' ', 64 << 20);
        let url = addr.replace("tcp://", "http://");
        let read = curl_post(&url, b"{}", 1 << 20);
        let response = read.unwrap_or_else(|e| panic!("curl: {e}"));
        assert!(response.exceeded);
        assert_eq!(response.body.len(), 1 << 20);
        let ok = format!("{head}{OK_BODY}");
        let ok: &'static str = Box::leak(ok.into_boxed_str());
        let url = serve_once(ok, b' ', 0).replace("tcp://", "http://");
        let read = curl_post(&url, b"{}", 1 << 20);
        let response = read.unwrap_or_else(|e| panic!("curl: {e}"));
        assert!(!response.exceeded);
        assert_eq!(response.body, OK_BODY.as_bytes());
    }

    // curl decodes a chunked body itself but still prints its
    // `Transfer-Encoding: chunked` header, so the HTTPS path must not
    // decode the body a second time.
    #[test]
    fn curl_output_of_a_chunked_response_is_read_once() {
        let raw = String::from_utf8(one_byte_chunks(OK_BODY.as_bytes())).unwrap_or_default();
        let raw: &'static str = Box::leak(raw.into_boxed_str());
        let url = serve_once(raw, b' ', 0).replace("tcp://", "http://");
        let read = curl_post(&url, b"{}", 1 << 20);
        let response = read.unwrap_or_else(|e| panic!("curl: {e}"));
        assert!(!response.exceeded);
        assert_eq!(response.body, OK_BODY.as_bytes());
    }

    // Go's transport stops at 10 MiB of response headers.
    #[test]
    fn headers_over_10_mib_are_rejected() {
        let mut raw = b"HTTP/1.1 200 OK\r\nX-Fill: ".to_vec();
        raw.resize(RESPONSE_HEADER_BYTES_MAX + 1, b'a');
        raw.extend_from_slice(b"\r\n\r\n");
        let result = read_http(&raw[..], Chunks::Framed, 1024);
        assert_eq!(result.err().as_deref(), Some("malformed HTTP response"));
    }

    /// The default response body cap is Go's 512 MiB.
    #[test]
    fn the_default_limit_is_go_s() {
        assert_eq!(RESPONSE_BODY_BYTES_MAX, 512 * 1024 * 1024);
        assert_eq!(
            client_for("tcp://localhost:26657").response_body_bytes_max,
            RESPONSE_BODY_BYTES_MAX
        );
    }

    /// Without an RPC address the client reports offline mode.
    #[test]
    fn offline() {
        set_rpc_address(None);
        assert_eq!(
            client().err().as_deref(),
            Some("no RPC client is defined in offline mode")
        );
    }
}
