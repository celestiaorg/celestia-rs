//! State-sync wire messages (`statesync/messages.go`, proto
//! `tendermint.statesync.Message`).

use celestia_core_proto::tendermint::statesync as pb;
use prost::Message as _;

/// `SnapshotChannel`.
pub const SNAPSHOT_CHANNEL: u8 = 0x60;
/// `ChunkChannel`.
pub const CHUNK_CHANNEL: u8 = 0x61;
/// `snapshotMsgSize`.
pub const SNAPSHOT_MSG_SIZE: usize = 4_000_000;
/// `chunkMsgSize`.
pub const CHUNK_MSG_SIZE: usize = 16_000_000;
/// `recentSnapshots`.
pub const RECENT_SNAPSHOTS: usize = 10;

/// A decoded state-sync message.
#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    /// `SnapshotsRequest`.
    SnapshotsRequest,
    /// `SnapshotsResponse`.
    SnapshotsResponse(pb::SnapshotsResponse),
    /// `ChunkRequest`.
    ChunkRequest(pb::ChunkRequest),
    /// `ChunkResponse`.
    ChunkResponse(pb::ChunkResponse),
}

impl Msg {
    /// Wraps and encodes the message (`Message{sum}`).
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        use pb::message::Sum;
        let sum = match self {
            Self::SnapshotsRequest => Sum::SnapshotsRequest(pb::SnapshotsRequest {}),
            Self::SnapshotsResponse(m) => Sum::SnapshotsResponse(m.clone()),
            Self::ChunkRequest(m) => Sum::ChunkRequest(*m),
            Self::ChunkResponse(m) => Sum::ChunkResponse(m.clone()),
        };
        pb::Message { sum: Some(sum) }.encode_to_vec()
    }

    /// Decodes and unwraps a message.
    pub fn decode(bz: &[u8]) -> Result<Self, String> {
        use pb::message::Sum;
        let m = celestia_core_proto::gogo_decode::<pb::Message>(bz).map_err(|e| e.to_string())?;
        match m.sum {
            Some(Sum::SnapshotsRequest(_)) => Ok(Self::SnapshotsRequest),
            Some(Sum::SnapshotsResponse(m)) => Ok(Self::SnapshotsResponse(m)),
            Some(Sum::ChunkRequest(m)) => Ok(Self::ChunkRequest(m)),
            Some(Sum::ChunkResponse(m)) => Ok(Self::ChunkResponse(m)),
            None => Err("unknown message: <nil>".into()),
        }
    }
}

/// `ErrExceedsMaxSnapshotChunks` (prefix of the error message).
pub const ERR_EXCEEDS_MAX_SNAPSHOT_CHUNKS: &str =
    "amount of chunks in the snapshot exceeds the maximum allowed number of chunks";

/// `validateMsg`. A proto3 `bytes` field cannot be told apart from an
/// absent one after decoding, so "chunk cannot be nil" covers empty chunks
/// (Go never encodes an empty, non-nil chunk either).
pub fn validate_msg(msg: &Msg, max_snapshot_chunks: u32) -> Result<(), String> {
    match msg {
        Msg::ChunkRequest(m) => {
            if m.height == 0 {
                return Err("height cannot be 0".into());
            }
        }
        Msg::ChunkResponse(m) => {
            if m.height == 0 {
                return Err("height cannot be 0".into());
            }
            if m.missing && !m.chunk.is_empty() {
                return Err("missing chunk cannot have contents".into());
            }
            if !m.missing && m.chunk.is_empty() {
                return Err("chunk cannot be nil".into());
            }
        }
        Msg::SnapshotsRequest => {}
        Msg::SnapshotsResponse(m) => return validate_offer(m, max_snapshot_chunks),
    }
    Ok(())
}

pub(crate) fn validate_offer(
    m: &pb::SnapshotsResponse,
    max_snapshot_chunks: u32,
) -> Result<(), String> {
    if m.height == 0 {
        return Err("height cannot be 0".into());
    }
    if m.hash.is_empty() {
        return Err("snapshot has no hash".into());
    }
    if m.chunks == 0 {
        return Err("snapshot has no chunks".into());
    }
    if m.chunks > max_snapshot_chunks {
        return Err(format!(
            "{ERR_EXCEEDS_MAX_SNAPSHOT_CHUNKS}: snapshot response chunk count: {}, maximum chunks: {max_snapshot_chunks}",
            m.chunks
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wire encodings from Go's `messages_test.go` (`TestStateSyncVectors`).
    #[test]
    fn go_vectors() {
        let cases: [(Msg, &str); 4] = [
            (Msg::SnapshotsRequest, "0a00"),
            (
                Msg::SnapshotsResponse(pb::SnapshotsResponse {
                    height: 1,
                    format: 2,
                    chunks: 3,
                    hash: b"chuck hash".to_vec(),
                    metadata: b"snapshot metadata".to_vec(),
                }),
                "1225080110021803220a636875636b20686173682a11736e617073686f74206d65746164617461",
            ),
            (
                Msg::ChunkRequest(pb::ChunkRequest {
                    height: 1,
                    format: 2,
                    index: 3,
                }),
                "1a06080110021803",
            ),
            (
                Msg::ChunkResponse(pb::ChunkResponse {
                    height: 1,
                    format: 2,
                    index: 3,
                    chunk: b"it's a chunk".to_vec(),
                    missing: false,
                }),
                "2214080110021803220c697427732061206368756e6b",
            ),
        ];
        for (m, want) in &cases {
            assert_eq!(hex(&m.encode()), *want);
            assert_eq!(Msg::decode(&m.encode()).ok().as_ref(), Some(m));
        }
    }

    fn hex(b: &[u8]) -> String {
        ::hex::encode(b)
    }

    #[test]
    fn validate() {
        let ok = |m: Msg| validate_msg(&m, 10);
        assert_eq!(
            ok(Msg::ChunkResponse(pb::ChunkResponse {
                height: 1,
                missing: true,
                chunk: vec![1],
                ..Default::default()
            })),
            Err("missing chunk cannot have contents".into())
        );
        assert_eq!(
            ok(Msg::ChunkResponse(pb::ChunkResponse {
                height: 1,
                ..Default::default()
            })),
            Err("chunk cannot be nil".into())
        );
        assert!(
            ok(Msg::SnapshotsResponse(pb::SnapshotsResponse {
                height: 1,
                chunks: 11,
                hash: vec![1],
                ..Default::default()
            }))
            .is_err_and(|e| e.starts_with(ERR_EXCEEDS_MAX_SNAPSHOT_CHUNKS))
        );
    }

    /// Every message a peer can send that the reactor must refuse, with
    /// Go's reason, and the limits at which a message is still fine.
    #[test]
    fn peer_messages_are_validated_like_go() {
        let offer = |height, chunks, hash: &[u8]| {
            Msg::SnapshotsResponse(pb::SnapshotsResponse {
                height,
                format: 1,
                chunks,
                hash: hash.to_vec(),
                metadata: Vec::new(),
            })
        };
        let chunk = |height, chunk: &[u8], missing| {
            Msg::ChunkResponse(pb::ChunkResponse {
                height,
                format: 1,
                index: 0,
                chunk: chunk.to_vec(),
                missing,
            })
        };
        let request = |height| {
            Msg::ChunkRequest(pb::ChunkRequest {
                height,
                format: 1,
                index: 0,
            })
        };
        let bad: [(Msg, String); 8] = [
            (request(0), "height cannot be 0".into()),
            (chunk(0, b"x", false), "height cannot be 0".into()),
            (
                chunk(1, b"x", true),
                "missing chunk cannot have contents".into(),
            ),
            (chunk(1, b"", false), "chunk cannot be nil".into()),
            (offer(0, 1, b"h"), "height cannot be 0".into()),
            (offer(1, 1, b""), "snapshot has no hash".into()),
            (offer(1, 0, b"h"), "snapshot has no chunks".into()),
            (
                offer(1, 11, b"h"),
                format!(
                    "{ERR_EXCEEDS_MAX_SNAPSHOT_CHUNKS}: snapshot response chunk count: 11, maximum chunks: 10"
                ),
            ),
        ];
        for (msg, want) in bad {
            assert_eq!(validate_msg(&msg, 10), Err(want), "{msg:?}");
        }
        for good in [
            Msg::SnapshotsRequest,
            request(1),
            request(u64::MAX),
            chunk(1, b"x", false),
            chunk(1, b"", true),
            offer(1, 10, b"h"),
            offer(u64::MAX, 1, b"h"),
        ] {
            assert_eq!(validate_msg(&good, 10), Ok(()), "{good:?}");
        }
    }

    /// Bytes that are not one of the four messages do not decode.
    #[test]
    fn unknown_or_malformed_messages_do_not_decode() {
        assert_eq!(Msg::decode(&[]), Err("unknown message: <nil>".into()));
        // An unknown field number only.
        assert_eq!(
            Msg::decode(&[0x7a, 0x00]),
            Err("unknown message: <nil>".into())
        );
        // A truncated chunk response.
        let mut wire = Msg::ChunkResponse(pb::ChunkResponse {
            height: 1,
            format: 2,
            index: 3,
            chunk: b"it's a chunk".to_vec(),
            missing: false,
        })
        .encode();
        wire.truncate(wire.len() - 1);
        assert!(Msg::decode(&wire).is_err());
        assert!(Msg::decode(&[0xff]).is_err());
    }
}
