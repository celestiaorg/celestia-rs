//! Recording format for ABCI traffic captured by `abci-recorder`.
//!
//! A recording is a flat sequence of records:
//! `conn: u32 LE | dir: u8 (0 = request, 1 = response) | len: u32 LE | bytes`.
//! Records of one connection appear in wire order, which (ABCI being
//! strictly ordered per connection) pairs the n-th request with the n-th
//! response.

use std::io;

use celestia_core_proto::abci::{Request, Response};
use prost::Message;

/// Direction of a recorded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// celestia-core → app.
    Request,
    /// app → celestia-core.
    Response,
}

/// One recorded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// Connection index in accept order.
    pub conn: u32,
    /// Frame direction.
    pub dir: Direction,
    /// Raw protobuf bytes (without length prefix).
    pub bytes: Vec<u8>,
}

impl Record {
    /// Serializes this record.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(9 + self.bytes.len());
        out.extend_from_slice(&self.conn.to_le_bytes());
        out.push(match self.dir {
            Direction::Request => 0,
            Direction::Response => 1,
        });
        let len = u32::try_from(self.bytes.len()).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&self.bytes);
        out
    }
}

/// Parses a whole recording.
pub fn parse(mut data: &[u8]) -> io::Result<Vec<Record>> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    let mut out = Vec::new();
    while !data.is_empty() {
        if data.len() < 9 {
            return Err(bad("truncated record header"));
        }
        let conn = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let dir = match data[4] {
            0 => Direction::Request,
            1 => Direction::Response,
            _ => return Err(bad("bad direction byte")),
        };
        let len = u32::from_le_bytes([data[5], data[6], data[7], data[8]]) as usize;
        data = &data[9..];
        if data.len() < len {
            return Err(bad("truncated record body"));
        }
        out.push(Record {
            conn,
            dir,
            bytes: data[..len].to_vec(),
        });
        data = &data[len..];
    }
    Ok(out)
}

/// A decoded request/response exchange.
#[derive(Debug, Clone, PartialEq)]
pub struct Exchange {
    /// Connection index.
    pub conn: u32,
    /// The request.
    pub request: Request,
    /// The app's response.
    pub response: Response,
}

fn read_varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *b.get(*i)?;
        *i += 1;
        v |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

fn write_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(u8::try_from(v & 0x7f).unwrap_or(0) | 0x80);
        v >>= 7;
    }
    out.push(u8::try_from(v).unwrap_or(0));
}

/// Go's protobuf does not validate UTF-8, so recorded tx logs can hold raw
/// bytes (e.g. authz's "failed to delete grant with key <raw key>"). Makes
/// the `log`/`info` strings of FinalizeBlock tx results and CheckTx valid
/// UTF-8 (lossily) so the response decodes; consensus fields are untouched.
#[must_use]
pub fn sanitize_logs(bytes: &[u8]) -> Vec<u8> {
    // Field paths: Response.check_tx(9).{log 3, info 4};
    // Response.finalize_block(21).tx_results(2).{log 3, info 4};
    // Response.exception(1).error(1).
    fn fields(b: &[u8]) -> Option<Vec<(u64, u8, Vec<u8>)>> {
        let mut i = 0;
        let mut out = Vec::new();
        while i < b.len() {
            let key = read_varint(b, &mut i)?;
            let (num, wt) = (key >> 3, u8::try_from(key & 7).ok()?);
            let start = i;
            match wt {
                0 => {
                    read_varint(b, &mut i)?;
                }
                1 => i += 8,
                2 => {
                    let n = usize::try_from(read_varint(b, &mut i)?).ok()?;
                    let s = i;
                    i = s.checked_add(n)?;
                    out.push((num, wt, b.get(s..i)?.to_vec()));
                    continue;
                }
                5 => i += 4,
                _ => return None,
            }
            out.push((num, wt, b.get(start..i)?.to_vec()));
        }
        Some(out)
    }
    fn encode(fs: &[(u64, u8, Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (num, wt, v) in fs {
            write_varint(&mut out, (num << 3) | u64::from(*wt));
            if *wt == 2 {
                write_varint(&mut out, v.len() as u64);
            }
            out.extend_from_slice(v);
        }
        out
    }
    fn lossy(v: &[u8]) -> Vec<u8> {
        String::from_utf8_lossy(v).into_owned().into_bytes()
    }
    fn strings(b: &[u8], nums: &[u64]) -> Option<Vec<u8>> {
        let mut fs = fields(b)?;
        for f in &mut fs {
            if f.1 == 2 && nums.contains(&f.0) {
                f.2 = lossy(&f.2);
            }
        }
        Some(encode(&fs))
    }
    let run = || -> Option<Vec<u8>> {
        let mut top = fields(bytes)?;
        for f in &mut top {
            match (f.0, f.1) {
                (1 | 9, 2) => f.2 = strings(&f.2, if f.0 == 1 { &[1] } else { &[3, 4] })?,
                (21, 2) => {
                    let mut fb = fields(&f.2)?;
                    for r in &mut fb {
                        if r.0 == 2 && r.1 == 2 {
                            r.2 = strings(&r.2, &[3, 4])?;
                        }
                    }
                    f.2 = encode(&fb);
                }
                _ => {}
            }
        }
        Some(encode(&top))
    };
    run().unwrap_or_else(|| bytes.to_vec())
}

/// Pairs requests with responses per connection, preserving the global
/// order of requests.
pub fn exchanges(records: &[Record]) -> io::Result<Vec<Exchange>> {
    use std::collections::{BTreeMap, VecDeque};
    let bad = |m: String| io::Error::new(io::ErrorKind::InvalidData, m);
    let mut pending: BTreeMap<u32, VecDeque<usize>> = BTreeMap::new();
    let mut slots: Vec<(u32, Request, Option<Response>)> = Vec::new();
    for r in records {
        match r.dir {
            Direction::Request => {
                let req = Request::decode(r.bytes.as_slice()).map_err(|e| bad(e.to_string()))?;
                pending.entry(r.conn).or_default().push_back(slots.len());
                slots.push((r.conn, req, None));
            }
            Direction::Response => {
                let resp = Response::decode(r.bytes.as_slice())
                    .or_else(|_| Response::decode(sanitize_logs(&r.bytes).as_slice()))
                    .map_err(|e| bad(e.to_string()))?;
                let idx = pending
                    .get_mut(&r.conn)
                    .and_then(VecDeque::pop_front)
                    .ok_or_else(|| bad(format!("response without request on conn {}", r.conn)))?;
                slots[idx].2 = Some(resp);
            }
        }
    }
    Ok(slots
        .into_iter()
        .filter_map(|(conn, request, response)| {
            response.map(|response| Exchange {
                conn,
                request,
                response,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use celestia_core_proto::abci::{RequestEcho, ResponseEcho, request, response};

    #[test]
    fn roundtrip_and_pair() -> io::Result<()> {
        let req = Request {
            value: Some(request::Value::Echo(RequestEcho {
                message: "hi".into(),
            })),
        };
        let resp = Response {
            value: Some(response::Value::Echo(ResponseEcho {
                message: "hi".into(),
            })),
        };
        let recs = vec![
            Record {
                conn: 0,
                dir: Direction::Request,
                bytes: req.encode_to_vec(),
            },
            Record {
                conn: 1,
                dir: Direction::Request,
                bytes: req.encode_to_vec(),
            },
            Record {
                conn: 1,
                dir: Direction::Response,
                bytes: resp.encode_to_vec(),
            },
            Record {
                conn: 0,
                dir: Direction::Response,
                bytes: resp.encode_to_vec(),
            },
        ];
        let wire: Vec<u8> = recs.iter().flat_map(Record::encode).collect();
        assert_eq!(parse(&wire)?, recs);
        let ex = exchanges(&recs)?;
        assert_eq!(ex.len(), 2);
        assert_eq!(ex[0].conn, 0);
        assert_eq!(ex[1].conn, 1);
        assert_eq!(ex[0].response, resp);
        Ok(())
    }

    #[test]
    fn rejects_truncation() {
        assert!(parse(&[0, 0, 0, 0, 0, 5, 0, 0, 0, 1]).is_err());
        assert!(parse(&[0, 0]).is_err());
        assert!(parse(&[0, 0, 0, 0, 7, 0, 0, 0, 0]).is_err());
    }

    fn rec(conn: u32, dir: Direction, bytes: Vec<u8>) -> Record {
        Record { conn, dir, bytes }
    }

    fn echo_request(message: &str) -> Vec<u8> {
        Request {
            value: Some(request::Value::Echo(RequestEcho {
                message: message.into(),
            })),
        }
        .encode_to_vec()
    }

    fn echo_response(message: &str) -> Vec<u8> {
        Response {
            value: Some(response::Value::Echo(ResponseEcho {
                message: message.into(),
            })),
        }
        .encode_to_vec()
    }

    fn echoed(response: &Response) -> &str {
        match &response.value {
            Some(response::Value::Echo(e)) => &e.message,
            other => panic!("not an echo response: {other:?}"),
        }
    }

    /// Replaces the one occurrence of `marker` in `bytes` with bytes of the
    /// same length that are not UTF-8.
    fn corrupt_marker(mut bytes: Vec<u8>, marker: &str) -> Vec<u8> {
        let at = bytes
            .windows(marker.len())
            .position(|w| w == marker.as_bytes())
            .expect("marker present");
        for b in &mut bytes[at..at + marker.len()] {
            *b = 0xff;
        }
        bytes
    }

    #[test]
    fn parse_errors_name_the_damage() {
        let message = |data: &[u8]| parse(data).unwrap_err().to_string();
        assert_eq!(message(&[0; 8]), "truncated record header");
        assert_eq!(message(&[0, 0, 0, 0, 2, 0, 0, 0, 0]), "bad direction byte");
        assert_eq!(
            message(&[0, 0, 0, 0, 1, 2, 0, 0, 0, 0xaa]),
            "truncated record body"
        );
        // A good record followed by a torn one: nothing is returned.
        let mut wire = rec(7, Direction::Response, vec![1, 2, 3]).encode();
        wire.extend_from_slice(&[0, 0, 0]);
        assert_eq!(message(&wire), "truncated record header");
        // An empty recording and an empty record body are both valid.
        assert_eq!(parse(&[]).unwrap(), vec![]);
        let empty = rec(u32::MAX, Direction::Request, vec![]);
        assert_eq!(parse(&empty.encode()).unwrap(), vec![empty]);
    }

    #[test]
    fn responses_pair_with_requests_in_order_per_connection() -> io::Result<()> {
        // Two pipelined requests on connection 0, interleaved with
        // connection 1; one request is never answered.
        let recs = vec![
            rec(0, Direction::Request, echo_request("a")),
            rec(0, Direction::Request, echo_request("b")),
            rec(1, Direction::Request, echo_request("c")),
            rec(1, Direction::Response, echo_response("C")),
            rec(0, Direction::Response, echo_response("A")),
            rec(1, Direction::Request, echo_request("unanswered")),
            rec(0, Direction::Response, echo_response("B")),
        ];
        let ex = exchanges(&recs)?;
        let got: Vec<(u32, &str)> = ex.iter().map(|e| (e.conn, echoed(&e.response))).collect();
        // Global request order, each with its own connection's n-th response.
        assert_eq!(got, vec![(0, "A"), (0, "B"), (1, "C")]);
        Ok(())
    }

    #[test]
    fn unpaired_or_undecodable_records_are_errors() {
        let error = exchanges(&[rec(3, Direction::Response, echo_response("x"))]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "response without request on conn 3");
        // A response on another connection does not consume the request.
        let error = exchanges(&[
            rec(0, Direction::Request, echo_request("a")),
            rec(1, Direction::Response, echo_response("x")),
        ])
        .unwrap_err();
        assert_eq!(error.to_string(), "response without request on conn 1");
        // More responses than requests on one connection.
        let error = exchanges(&[
            rec(0, Direction::Request, echo_request("a")),
            rec(0, Direction::Response, echo_response("A")),
            rec(0, Direction::Response, echo_response("again")),
        ])
        .unwrap_err();
        assert_eq!(error.to_string(), "response without request on conn 0");
        for dir in [Direction::Request, Direction::Response] {
            let error = exchanges(&[
                rec(0, Direction::Request, echo_request("a")),
                rec(0, dir, vec![0xff, 0xff]),
            ])
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{dir:?}");
        }
    }

    #[test]
    fn sanitize_logs_repairs_only_log_and_info_strings() {
        use celestia_core_proto::abci::{
            ExecTxResult, ResponseCheckTx, ResponseException, ResponseFinalizeBlock,
        };
        let tx_result = |log: &str, info: &str| ExecTxResult {
            code: 5,
            data: vec![0xff, 0xfe],
            log: log.into(),
            info: info.into(),
            gas_wanted: 1000,
            gas_used: 900,
            codespace: "sdk".into(),
            ..Default::default()
        };
        let cases = [
            Response {
                value: Some(response::Value::CheckTx(ResponseCheckTx {
                    code: 5,
                    data: vec![0xff, 0xfe],
                    log: "LOGMARK".into(),
                    info: "info".into(),
                    gas_wanted: 1000,
                    gas_used: 900,
                    codespace: "sdk".into(),
                    ..Default::default()
                })),
            },
            Response {
                value: Some(response::Value::FinalizeBlock(ResponseFinalizeBlock {
                    tx_results: vec![tx_result("fine", ""), tx_result("log", "LOGMARK")],
                    app_hash: vec![0xff; 32],
                    ..Default::default()
                })),
            },
            Response {
                value: Some(response::Value::Exception(ResponseException {
                    error: "LOGMARK".into(),
                })),
            },
        ];
        for good in cases {
            let wire = good.encode_to_vec();
            // Valid responses come back byte for byte.
            assert_eq!(sanitize_logs(&wire), wire);
            let raw = corrupt_marker(wire, "LOGMARK");
            let fixed = Response::decode(sanitize_logs(&raw).as_slice()).unwrap();
            // Only the damaged string differs: each bad byte became U+FFFD.
            let mut want = good.clone();
            let replaced = "\u{fffd}".repeat("LOGMARK".len());
            match want.value.as_mut().unwrap() {
                response::Value::CheckTx(r) => r.log = replaced,
                response::Value::FinalizeBlock(r) => r.tx_results[1].info = replaced,
                response::Value::Exception(r) => r.error = replaced,
                other => panic!("unexpected {other:?}"),
            }
            assert_eq!(fixed, want);
            // `exchanges` does not need the repair: the decoder keeps string
            // bytes as Go wrote them, so the recorded bytes survive.
            let ex = exchanges(&[
                rec(0, Direction::Request, echo_request("a")),
                rec(0, Direction::Response, raw.clone()),
            ])
            .unwrap();
            assert_ne!(ex[0].response, want);
            assert_eq!(ex[0].response.encode_to_vec(), raw);
        }
    }

    #[test]
    fn sanitize_logs_does_not_touch_other_strings_or_malformed_input() {
        use celestia_core_proto::abci::ResponseCheckTx;
        // Invalid UTF-8 in a string that is not a log or info field stays
        // as recorded.
        let wire = Response {
            value: Some(response::Value::CheckTx(ResponseCheckTx {
                log: "log".into(),
                codespace: "LOGMARK".into(),
                ..Default::default()
            })),
        }
        .encode_to_vec();
        let raw = corrupt_marker(wire, "LOGMARK");
        assert_eq!(sanitize_logs(&raw), raw);
        // Input that is not a protobuf message is returned unchanged:
        // a truncated varint, a length past the end, an unknown wire type,
        // truncated fixed-width fields, and a varint longer than ten bytes.
        let mut long_varint = vec![0x08];
        long_varint.extend_from_slice(&[0x80; 10]);
        long_varint.push(1);
        for bad in [
            vec![0x80],
            vec![0x0a, 0x05, b'a'],
            vec![0x0b, 0x00],
            vec![0x09, 1, 2, 3],
            vec![0x0d, 1, 2],
            vec![0x4a, 0x02, 0x1a, 0x09],
            long_varint,
        ] {
            assert_eq!(sanitize_logs(&bad), bad, "{bad:?}");
        }
        // Unknown fields of every wire type survive, in order.
        let mut mixed = vec![0x08, 0x96, 0x01]; // field 1, varint 150
        mixed.extend_from_slice(&[0x11, 1, 2, 3, 4, 5, 6, 7, 8]); // field 2, fixed64
        mixed.extend_from_slice(&[0x1d, 9, 8, 7, 6]); // field 3, fixed32
        mixed.extend_from_slice(&[0x22, 0x02, 0xff, 0xfe]); // field 4, bytes
        assert_eq!(sanitize_logs(&mixed), mixed);
    }

    #[test]
    fn sanitize_logs_keeps_unknown_fields_next_to_a_repaired_log() {
        // A CheckTx response (field 9) with unknown fixed32, fixed64 and
        // varint fields around a log (field 3) that is not UTF-8.
        let unknown_before = [0xf5, 0x01, 1, 2, 3, 4]; // field 30, fixed32
        let unknown_after = [
            0xf9, 0x01, 1, 2, 3, 4, 5, 6, 7, 8, // field 31, fixed64
            0x80, 0x02, 0x96, 0x01, // field 32, varint 150
        ];
        let message = |log: &[u8]| {
            let mut inner = unknown_before.to_vec();
            inner.extend_from_slice(&[0x1a, u8::try_from(log.len()).unwrap()]);
            inner.extend_from_slice(log);
            inner.extend_from_slice(&unknown_after);
            let mut outer = vec![0x4a, u8::try_from(inner.len()).unwrap()];
            outer.extend_from_slice(&inner);
            outer
        };
        assert_eq!(
            sanitize_logs(&message(&[b'a', 0xff, b'b'])),
            message("a\u{fffd}b".as_bytes())
        );
    }
}
