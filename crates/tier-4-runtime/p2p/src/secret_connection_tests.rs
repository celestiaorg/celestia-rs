//! SecretConnection tests: handshake authentication and frame integrity.

use super::*;

#[test]
fn remote_auth_rejects_weak_identity_before_zip215_verification() {
    let mut identity = [0; 32];
    identity[0] = 1;
    let mut zip215_signature = [0; 64];
    zip215_signature[0] = 1;
    let challenge = [9; 32];
    assert!(crypto::ed25519::verify(
        &identity,
        &challenge,
        &zip215_signature
    ));
    assert!(matches!(
        verify_remote_auth(&identity, &challenge, &zip215_signature),
        Err(SecretConnectionError::InvalidRemoteAuthenticationKey(
            crypto::ed25519::Error::SmallOrderAuthorityKey
        ))
    ));

    let node_key = NodeKey::from_seed(&[7; 32]);
    assert!(
        verify_remote_auth(
            &node_key.public_key(),
            &challenge,
            &node_key.sign(&challenge)
        )
        .is_ok()
    );
}

#[tokio::test]
async fn handshake_roundtrip_and_data() {
    let (a, b) = tokio::io::duplex(1 << 16);
    let ka = NodeKey::from_seed(&[1; 32]);
    let kb = NodeKey::from_seed(&[2; 32]);
    let (ra, rb) = tokio::join!(
        SecretConnection::handshake(a, &ka),
        SecretConnection::handshake(b, &kb)
    );
    let (ra, rb) = (ra.unwrap(), rb.unwrap());
    assert_eq!(ra.remote_id(), kb.id());
    assert_eq!(rb.remote_id(), ka.id());
    let (_, mut wa) = ra.into_split();
    let (mut rdb, _) = rb.into_split();
    let msg: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    wa.write_all_bytes(&msg).await.unwrap();
    let mut got = vec![0u8; msg.len()];
    rdb.read_exact_bytes(&mut got).await.unwrap();
    assert_eq!(got, msg);
}

/// The low-order-point error reads as Go's message.
#[test]
fn small_order_remote_pubkey_error_message() {
    assert_eq!(
        SecretConnectionError::SmallOrderRemotePubKey.to_string(),
        "detected low order point from remote peer"
    );
}

/// A sink that cannot reset its transport closes gracefully on abort.
#[tokio::test]
async fn default_abort_shuts_the_write_side_down() {
    use tokio::io::AsyncReadExt;
    let (a, mut b) = tokio::io::duplex(1 << 16);
    let mut w = Plain(a);
    w.write_all_bytes(b"bye").await.unwrap();
    w.abort_bytes().await.unwrap();
    let mut got = Vec::new();
    b.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"bye");
}

/// Without a socket handle, `Abortable` passes writes through and its
/// abort falls back to a graceful shutdown.
#[tokio::test]
async fn abortable_without_socket_shuts_down_on_abort() {
    use tokio::io::AsyncReadExt;
    let (a, mut b) = tokio::io::duplex(1 << 16);
    let mut w = Abortable::new(Plain(a), None);
    w.write_all_bytes(b"hi").await.unwrap();
    w.flush_bytes().await.unwrap();
    w.abort_bytes().await.unwrap();
    let mut got = Vec::new();
    b.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"hi");
    w.shutdown_bytes().await.unwrap();
}

/// `abort_bytes` resets a TCP connection: data the peer has not read is
/// discarded instead of held in kernel buffers until the peer reads it.
#[tokio::test]
async fn abort_resets_tcp_connection() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (dialed, accepted) = tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
    let (a, (mut b, _)) = (dialed.unwrap(), accepted.unwrap());
    let abort = socket2::SockRef::from(&a).try_clone().unwrap();
    let (ra, wa) = tokio::io::split(a);
    let mut wa = Abortable::new(Plain(wa), Some(abort));
    // Fill the kernel buffers: the peer does not read yet.
    let chunk = vec![7u8; 64 * 1024];
    while tokio::time::timeout(
        std::time::Duration::from_millis(100),
        wa.write_all_bytes(&chunk),
    )
    .await
    .is_ok()
    {}
    wa.abort_bytes().await.unwrap();
    drop((ra, wa));
    let mut sink = vec![0u8; 64 * 1024];
    let err = loop {
        match b.read(&mut sink).await {
            Ok(0) => panic!("peer saw a graceful close (FIN), want a reset"),
            Ok(_) => {}
            Err(e) => break e,
        }
    };
    assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
}

/// Low-order points (from the Go test suite's blacklist) are rejected.
#[tokio::test]
async fn rejects_low_order_points() {
    let low_order: [[u8; 32]; 3] = [
        [0; 32],
        {
            let mut p = [0; 32];
            p[0] = 1;
            p
        },
        hex::decode("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800")
            .unwrap()
            .try_into()
            .unwrap(),
    ];
    for point in low_order {
        let (a, mut b) = tokio::io::duplex(1 << 16);
        let k = NodeKey::from_seed(&[3; 32]);
        let peer = async move {
            b.write_all(&encode_delimited(&BytesValue {
                value: point.to_vec(),
            }))
            .await
            .unwrap();
            b
        };
        let (res, _b) = tokio::join!(SecretConnection::handshake(a, &k), peer);
        assert!(matches!(
            res,
            Err(SecretConnectionError::SmallOrderRemotePubKey)
        ));
    }
}

// ---------------------------------------------------------------------
// A peer that does the handshake by hand, so that a test can send a wrong
// authentication message or damage frames.

type Duplex = tokio::io::DuplexStream;

struct ManualPeer {
    reader: SecretReader<ReadHalf<Duplex>>,
    writer: SecretWriter<WriteHalf<Duplex>>,
    challenge: [u8; 32],
}

/// The key exchange of the handshake, without the authentication message.
async fn manual_peer(stream: Duplex, eph_secret: [u8; 32]) -> ManualPeer {
    let (mut rd, mut wr) = tokio::io::split(stream);
    let secret = StaticSecret::from(eph_secret);
    let local = XPublicKey::from(&secret).to_bytes();
    wr.write_all(&encode_delimited(&BytesValue {
        value: local.to_vec(),
    }))
    .await
    .unwrap();
    let (body, _) = read_delimited(&mut Plain(&mut rd), HANDSHAKE_MAX_MSG)
        .await
        .unwrap();
    let remote: [u8; 32] = <BytesValue as prost::Message>::decode(body.as_slice())
        .unwrap()
        .value
        .try_into()
        .unwrap();
    let (lo, hi) = if local < remote {
        (local, remote)
    } else {
        (remote, local)
    };
    let mut transcript = Transcript::new(b"TENDERMINT_SECRET_CONNECTION_TRANSCRIPT_HASH");
    transcript.append_message(b"EPHEMERAL_LOWER_PUBLIC_KEY", &lo);
    transcript.append_message(b"EPHEMERAL_UPPER_PUBLIC_KEY", &hi);
    let dh = secret.diffie_hellman(&XPublicKey::from(remote)).to_bytes();
    transcript.append_message(b"DH_SECRET", &dh);
    let (recv_key, send_key) = derive_secrets(&dh, local == lo).unwrap();
    let mut challenge = [0u8; 32];
    transcript.challenge_bytes(b"SECRET_CONNECTION_MAC", &mut challenge);
    ManualPeer {
        reader: SecretReader {
            inner: rd,
            cipher: ChaCha20Poly1305::new(Key::from_slice(&recv_key)),
            nonce: NonceCounter::default(),
            buf: Vec::new(),
            pos: 0,
        },
        writer: SecretWriter {
            inner: wr,
            cipher: ChaCha20Poly1305::new(Key::from_slice(&send_key)),
            nonce: NonceCounter::default(),
            frame: [0u8; TOTAL_FRAME_SIZE],
        },
        challenge,
    }
}

fn auth_message(pub_key: Option<pbcrypto::public_key::Sum>, sig: Vec<u8>) -> Vec<u8> {
    encode_delimited(&pb::AuthSigMessage {
        pub_key: pub_key.map(|sum| pbcrypto::PublicKey { sum: Some(sum) }),
        sig,
    })
}

fn ed25519(key: &[u8]) -> Option<pbcrypto::public_key::Sum> {
    Some(pbcrypto::public_key::Sum::Ed25519(key.to_vec()))
}

/// Runs a real handshake against a manual peer that sends
/// `auth(challenge)` as its (encrypted) authentication message.
async fn handshake_against(
    auth: impl FnOnce([u8; 32]) -> Vec<u8>,
) -> Result<SecretConnection<Duplex>, SecretConnectionError> {
    let (a, b) = tokio::io::duplex(1 << 16);
    let local = NodeKey::from_seed(&[1; 32]);
    let peer = async move {
        let mut peer = manual_peer(b, [5; 32]).await;
        let message = auth(peer.challenge);
        peer.writer.write_all_bytes(&message).await.unwrap();
        peer
    };
    let (result, _peer) = tokio::join!(SecretConnection::handshake(a, &local), peer);
    result
}

/// The peer is authenticated only by a valid signature of its claimed
/// ed25519 key over this handshake's challenge.
#[tokio::test]
async fn peer_authentication_requires_a_signature_over_this_handshakes_challenge() {
    let key = NodeKey::from_seed(&[2; 32]);
    let other = NodeKey::from_seed(&[3; 32]);
    let public = key.public_key();

    let conn = handshake_against(|c| auth_message(ed25519(&public), key.sign(&c).to_vec()))
        .await
        .unwrap();
    assert_eq!(conn.remote_pubkey(), public);
    assert_eq!(conn.remote_id(), key.id());
    assert_eq!(
        format!("{conn:?}"),
        format!("SecretConnection(remote={})", key.id())
    );

    // A signature over another handshake's challenge (a replayed message).
    let replayed = handshake_against(|mut c| {
        c[0] ^= 1;
        auth_message(ed25519(&public), key.sign(&c).to_vec())
    })
    .await;
    assert!(matches!(
        replayed,
        Err(SecretConnectionError::ChallengeVerificationFailed)
    ));
    // Another key's signature under the claimed identity.
    let impersonated =
        handshake_against(|c| auth_message(ed25519(&public), other.sign(&c).to_vec())).await;
    assert!(matches!(
        impersonated,
        Err(SecretConnectionError::ChallengeVerificationFailed)
    ));
    // A signature of the wrong length, or none.
    for cut in [63, 0] {
        let short =
            handshake_against(|c| auth_message(ed25519(&public), key.sign(&c)[..cut].to_vec()))
                .await;
        assert!(
            matches!(
                short,
                Err(SecretConnectionError::ChallengeVerificationFailed)
            ),
            "{cut}"
        );
    }
    let error = replayed.err().unwrap();
    assert_eq!(error.to_string(), "challenge verification failed");
}

/// Go's `%T` name for each key type, used in the unsupported-key error.
#[test]
fn key_type_names_match_go() {
    use pbcrypto::public_key::Sum;
    assert_eq!(go_key_type(&Sum::Ed25519(vec![])), "ed25519.PubKey");
    assert_eq!(go_key_type(&Sum::Secp256k1(vec![])), "secp256k1.PubKey");
    assert_eq!(go_key_type(&Sum::Mldsa65(vec![])), "mldsa65.PubKey");
}

/// An identity key that is not a usable ed25519 key is refused with the
/// reason, whatever the signature is.
#[tokio::test]
async fn peer_identity_key_must_be_a_full_size_ed25519_key() {
    let key = NodeKey::from_seed(&[2; 32]);
    let public = key.public_key();
    let secp = handshake_against(|c| {
        auth_message(
            Some(pbcrypto::public_key::Sum::Secp256k1(vec![2; 33])),
            key.sign(&c).to_vec(),
        )
    })
    .await
    .err()
    .unwrap();
    assert!(matches!(secp, SecretConnectionError::UnsupportedKey(_)));
    assert_eq!(
        secp.to_string(),
        "expected ed25519 pubkey, got secp256k1.PubKey"
    );

    // A full-size ML-DSA-65 key does not fit in the handshake message.
    let mldsa_full = handshake_against(|c| {
        auth_message(
            Some(pbcrypto::public_key::Sum::Mldsa65(vec![2; 1952])),
            key.sign(&c).to_vec(),
        )
    })
    .await
    .err()
    .unwrap();
    assert_eq!(
        mldsa_full.to_string(),
        "message exceeds max size (2024 > 1024)"
    );
    // celestia-core v0.42 skips field 4 (a nil key); #3891 decodes it.
    let mldsa = handshake_against(|c| {
        auth_message(
            Some(pbcrypto::public_key::Sum::Mldsa65(vec![2; 32])),
            key.sign(&c).to_vec(),
        )
    })
    .await
    .err()
    .unwrap();
    let want = [
        "handshake decode: nil PublicKey",
        "expected ed25519 pubkey, got mldsa65.PubKey",
    ];
    assert_eq!(
        mldsa.to_string(),
        want[usize::from(celestia_core_proto::MLDSA65_CONSENSUS)]
    );

    let missing = handshake_against(|c| auth_message(None, key.sign(&c).to_vec()))
        .await
        .err()
        .unwrap();
    assert_eq!(missing.to_string(), "handshake decode: nil PublicKey");

    for len in [0, 31, 33] {
        let wrong_size =
            handshake_against(|c| auth_message(ed25519(&vec![7; len]), key.sign(&c).to_vec()))
                .await
                .err()
                .unwrap();
        assert_eq!(
            wrong_size.to_string(),
            format!("handshake decode: invalid ed25519 key size {len}")
        );
    }

    // A small-order identity with a signature that ZIP-215 accepts.
    let mut identity = [0u8; 32];
    identity[0] = 1;
    let mut signature = vec![0u8; 64];
    signature[0] = 1;
    let weak = handshake_against(|_| auth_message(ed25519(&identity), signature))
        .await
        .err()
        .unwrap();
    assert!(matches!(
        weak,
        SecretConnectionError::InvalidRemoteAuthenticationKey(
            crypto::ed25519::Error::SmallOrderAuthorityKey
        )
    ));
    assert!(
        weak.to_string()
            .starts_with("invalid remote authentication key: "),
        "{weak}"
    );
    let _ = public;
}

/// Handshake messages that do not decode, or that are larger than a
/// handshake message can be, end the handshake.
#[tokio::test]
async fn malformed_or_oversized_handshake_messages_are_refused() {
    // Not a protobuf message.
    let garbage = handshake_against(|_| vec![3, 0xff, 0xff, 0xff])
        .await
        .err()
        .unwrap();
    assert!(
        matches!(garbage, SecretConnectionError::Decode(_)),
        "{garbage}"
    );
    // A length prefix over the handshake limit, inside the encrypted channel.
    let mut prefix = Vec::new();
    put_uvarint(&mut prefix, HANDSHAKE_MAX_MSG as u64 + 1);
    let oversized = handshake_against(|_| prefix).await.err().unwrap();
    let SecretConnectionError::Io(io_error) = &oversized else {
        panic!("{oversized}");
    };
    assert_eq!(io_error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        oversized.to_string(),
        "message exceeds max size (1025 > 1024)"
    );

    // The same limit holds for the unencrypted ephemeral key message.
    let (a, mut b) = tokio::io::duplex(1 << 16);
    let mut prefix = Vec::new();
    put_uvarint(&mut prefix, HANDSHAKE_MAX_MSG as u64 + 1);
    b.write_all(&prefix).await.unwrap();
    let error = SecretConnection::handshake(a, &NodeKey::from_seed(&[1; 32]))
        .await
        .err()
        .unwrap();
    assert_eq!(error.to_string(), "message exceeds max size (1025 > 1024)");

    // An ephemeral key message that is not a `BytesValue`.
    let (a, mut b) = tokio::io::duplex(1 << 16);
    b.write_all(&[2, 0x0a, 0x7f]).await.unwrap();
    let error = SecretConnection::handshake(a, &NodeKey::from_seed(&[1; 32]))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, SecretConnectionError::Decode(_)), "{error}");

    // The peer closes during the key exchange.
    let (a, b) = tokio::io::duplex(1 << 16);
    drop(b);
    let error = SecretConnection::handshake(a, &NodeKey::from_seed(&[1; 32]))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, SecretConnectionError::Io(_)), "{error}");
}

/// A party in the middle that runs its own key exchange with each side
/// and relays the authentication messages is detected by both sides: each
/// signature covers the challenge of another key exchange.
#[tokio::test]
async fn relayed_authentication_from_another_key_exchange_is_refused() {
    let (alice_end, middle_a) = tokio::io::duplex(1 << 16);
    let (bob_end, middle_b) = tokio::io::duplex(1 << 16);
    let alice = NodeKey::from_seed(&[1; 32]);
    let bob = NodeKey::from_seed(&[2; 32]);
    let middle = async move {
        let (mut to_alice, mut to_bob) = tokio::join!(
            manual_peer(middle_a, [8; 32]),
            manual_peer(middle_b, [9; 32])
        );
        assert_ne!(to_alice.challenge, to_bob.challenge);
        let (from_alice, from_bob) = tokio::join!(
            read_delimited(&mut to_alice.reader, HANDSHAKE_MAX_MSG),
            read_delimited(&mut to_bob.reader, HANDSHAKE_MAX_MSG)
        );
        let relay = |body: Vec<u8>| {
            let mut out = Vec::new();
            put_uvarint(&mut out, body.len() as u64);
            out.extend_from_slice(&body);
            out
        };
        to_alice
            .writer
            .write_all_bytes(&relay(from_bob.unwrap().0))
            .await
            .unwrap();
        to_bob
            .writer
            .write_all_bytes(&relay(from_alice.unwrap().0))
            .await
            .unwrap();
        (to_alice, to_bob)
    };
    let (seen_by_alice, seen_by_bob, _middle) = tokio::join!(
        SecretConnection::handshake(alice_end, &alice),
        SecretConnection::handshake(bob_end, &bob),
        middle
    );
    for result in [seen_by_alice, seen_by_bob] {
        assert!(matches!(
            result,
            Err(SecretConnectionError::ChallengeVerificationFailed)
        ));
    }
}

/// An established pair: `(a's reader, a's writer, b's reader, b's writer)`.
async fn connected_pair() -> (
    SecretReader<ReadHalf<Duplex>>,
    SecretWriter<WriteHalf<Duplex>>,
    SecretReader<ReadHalf<Duplex>>,
    SecretWriter<WriteHalf<Duplex>>,
) {
    let (a, b) = tokio::io::duplex(1 << 16);
    let (ka, kb) = (NodeKey::from_seed(&[1; 32]), NodeKey::from_seed(&[2; 32]));
    let (ra, rb) = tokio::join!(
        SecretConnection::handshake(a, &ka),
        SecretConnection::handshake(b, &kb)
    );
    let (ar, aw) = ra.unwrap().into_split();
    let (br, bw) = rb.unwrap().into_split();
    (ar, aw, br, bw)
}

async fn read_error(reader: &mut SecretReader<ReadHalf<Duplex>>) -> io::Error {
    let mut out = [0u8; 16];
    reader.read(&mut out).await.unwrap_err()
}

/// A frame that was changed in transit, in its body or its tag, fails
/// authentication and yields no data.
#[tokio::test]
async fn tampered_frames_fail_authentication() {
    for position in [
        0,
        DATA_LEN_SIZE + 2,
        TOTAL_FRAME_SIZE - 1,
        SEALED_FRAME_SIZE - 1,
    ] {
        let (_ar, mut aw, mut br, _bw) = connected_pair().await;
        let mut sealed = aw.seal(b"vote").unwrap();
        assert_eq!(sealed.len(), SEALED_FRAME_SIZE);
        sealed[position] ^= 0x01;
        aw.inner.write_all(&sealed).await.unwrap();
        let error = read_error(&mut br).await;
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{position}");
        assert_eq!(error.to_string(), "failed to decrypt SecretConnection");
        // Nothing of the frame is left to read.
        assert_eq!(br.pos, br.buf.len(), "{position}");
    }
}

/// Frames are bound to their position in the stream: a frame sent twice,
/// frames in another order, and a stream with a frame removed all fail.
#[tokio::test]
async fn replayed_reordered_and_dropped_frames_fail_authentication() {
    // Replay.
    let (_ar, mut aw, mut br, _bw) = connected_pair().await;
    let first = aw.seal(b"first").unwrap();
    aw.inner.write_all(&first).await.unwrap();
    aw.inner.write_all(&first).await.unwrap();
    let mut out = [0u8; 16];
    assert_eq!(br.read(&mut out).await.unwrap(), 5);
    assert_eq!(&out[..5], b"first");
    assert_eq!(
        read_error(&mut br).await.to_string(),
        "failed to decrypt SecretConnection"
    );

    // Reorder.
    let (_ar, mut aw, mut br, _bw) = connected_pair().await;
    let first = aw.seal(b"first").unwrap();
    let second = aw.seal(b"second").unwrap();
    aw.inner.write_all(&second).await.unwrap();
    aw.inner.write_all(&first).await.unwrap();
    assert_eq!(
        read_error(&mut br).await.to_string(),
        "failed to decrypt SecretConnection"
    );

    // A removed frame.
    let (_ar, mut aw, mut br, _bw) = connected_pair().await;
    let first = aw.seal(b"first").unwrap();
    let _removed = aw.seal(b"second").unwrap();
    let third = aw.seal(b"third").unwrap();
    aw.inner.write_all(&first).await.unwrap();
    aw.inner.write_all(&third).await.unwrap();
    assert_eq!(br.read(&mut out).await.unwrap(), 5);
    assert_eq!(
        read_error(&mut br).await.to_string(),
        "failed to decrypt SecretConnection"
    );

    // A frame from the other direction (reflected back to its sender).
    let (mut ar, mut aw, _br, mut bw) = connected_pair().await;
    let from_a = aw.seal(b"mine").unwrap();
    bw.inner.write_all(&from_a).await.unwrap();
    assert_eq!(
        read_error(&mut ar).await.to_string(),
        "failed to decrypt SecretConnection"
    );
}

/// A frame cut short by the end of the stream is an error, not data.
#[tokio::test]
async fn truncated_frame_is_an_unexpected_end() {
    let (ar, mut aw, mut br, _bw) = connected_pair().await;
    let sealed = aw.seal(b"vote").unwrap();
    aw.inner
        .write_all(&sealed[..SEALED_FRAME_SIZE - 1])
        .await
        .unwrap();
    aw.inner.shutdown().await.unwrap();
    drop(aw);
    drop(ar);
    let error = read_error(&mut br).await;
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
}

/// An authenticated frame whose length field is larger than a frame can
/// hold is refused (the peer has the keys, but may not make the reader
/// index past the frame).
#[tokio::test]
async fn authenticated_frame_with_an_oversized_length_is_refused() {
    for (len, ok) in [
        (DATA_MAX_SIZE, true),
        (DATA_MAX_SIZE + 1, false),
        (usize::MAX >> 32, false),
    ] {
        let (_ar, mut aw, mut br, _bw) = connected_pair().await;
        let mut frame = [0x5au8; TOTAL_FRAME_SIZE];
        frame[..DATA_LEN_SIZE].copy_from_slice(&u32::try_from(len).unwrap().to_le_bytes());
        let nonce = aw.nonce.next().unwrap();
        let tag = aw
            .cipher
            .encrypt_in_place_detached(&nonce, &[], &mut frame)
            .unwrap();
        aw.inner.write_all(&frame).await.unwrap();
        aw.inner.write_all(&tag).await.unwrap();
        let mut out = vec![0u8; DATA_MAX_SIZE + 8];
        let result = br.read(&mut out).await;
        if ok {
            assert_eq!(result.unwrap(), DATA_MAX_SIZE);
            assert!(out[..DATA_MAX_SIZE].iter().all(|b| *b == 0x5a));
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{len}");
            assert_eq!(error.to_string(), "chunkLength is greater than dataMaxSize");
        }
    }
}

/// Data is split into frames of at most 1024 bytes; an empty write sends
/// nothing; a read never returns more than one frame.
#[tokio::test]
async fn writes_are_chunked_and_reads_return_at_most_one_frame() {
    let (_ar, mut aw, mut br, _bw) = connected_pair().await;
    assert_eq!(aw.seal(&[]).unwrap(), Vec::<u8>::new());
    let data: Vec<u8> = (0..DATA_MAX_SIZE * 2 + 10)
        .map(|i| u8::try_from(i % 251).unwrap())
        .collect();
    let sealed = aw.seal(&data).unwrap();
    assert_eq!(sealed.len(), 3 * SEALED_FRAME_SIZE);
    aw.inner.write_all(&sealed).await.unwrap();
    let mut out = vec![0u8; data.len()];
    assert_eq!(br.read(&mut out).await.unwrap(), DATA_MAX_SIZE);
    assert_eq!(
        br.read(&mut out[DATA_MAX_SIZE..]).await.unwrap(),
        DATA_MAX_SIZE
    );
    assert_eq!(br.read(&mut out[2 * DATA_MAX_SIZE..]).await.unwrap(), 10);
    assert_eq!(out, data);
    // One frame for the handshake's authentication message, three for the data.
    assert_eq!(format!("{br:?}"), "SecretReader { nonce: 4, .. }");
    assert_eq!(format!("{aw:?}"), "SecretWriter { nonce: 4, .. }");
}

/// The nonce counter refuses to wrap: a session cannot reuse a nonce.
#[test]
fn nonce_counter_never_wraps() {
    let mut counter = NonceCounter(u64::MAX - 1);
    let last = counter.next().unwrap();
    assert_eq!(&last[4..], &(u64::MAX - 1).to_le_bytes());
    assert_eq!(&last[..4], &[0; 4]);
    let error = counter.next().unwrap_err();
    assert_eq!(error.to_string(), "can't increase nonce without overflow");
    // The counter stays where it was: the failure is permanent.
    assert!(counter.next().is_err());
}

/// The length-prefix reader: Go's `binary.ReadUvarint` limits.
#[tokio::test]
async fn uvarint_and_delimited_limits() {
    let read = |bytes: Vec<u8>| async move {
        let mut src = Plain(bytes.as_slice());
        read_uvarint(&mut src).await
    };
    let mut max = Vec::new();
    put_uvarint(&mut max, u64::MAX);
    assert_eq!(max.len(), 10);
    assert_eq!(read(max.clone()).await.unwrap(), (u64::MAX, 10));
    assert_eq!(read(vec![0]).await.unwrap(), (0, 1));
    // An eleventh byte, or more than one bit in the tenth.
    for bad in [vec![0x80; 11], {
        let mut v = vec![0xff; 9];
        v.push(2);
        v
    }] {
        let error = read(bad).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            "binary: varint overflows a 64-bit integer"
        );
    }
    // A truncated prefix.
    assert_eq!(
        read(vec![0x80]).await.unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
    // A length that does not fit Go's int is out of range, not "too large".
    let mut src = Plain(max.as_slice());
    let error = read_delimited(&mut src, usize::MAX).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("invalid out-of-range message length {}", u64::MAX)
    );
    // The limit is inclusive.
    let mut wire = Vec::new();
    put_uvarint(&mut wire, 4);
    wire.extend_from_slice(b"body");
    let mut src = Plain(wire.as_slice());
    assert_eq!(
        read_delimited(&mut src, 4).await.unwrap(),
        (b"body".to_vec(), 5)
    );
    let mut src = Plain(wire.as_slice());
    assert_eq!(
        read_delimited(&mut src, 3).await.unwrap_err().to_string(),
        "message exceeds max size (4 > 3)"
    );
}

/// After a frame fails authentication the stream is broken for good, as in
/// Go, which increments its receive nonce only after a successful open. A
/// reader that moved on to the next nonce would accept the following frame
/// and silently lose the failed one.
#[tokio::test]
async fn no_frame_is_accepted_after_a_failed_frame() {
    let (_ar, mut aw, mut br, _bw) = connected_pair().await;
    let mut damaged = aw.seal(b"first").unwrap();
    damaged[DATA_LEN_SIZE] ^= 1;
    let second = aw.seal(b"second").unwrap();
    let third = aw.seal(b"third").unwrap();
    aw.inner.write_all(&damaged).await.unwrap();
    aw.inner.write_all(&second).await.unwrap();
    aw.inner.write_all(&third).await.unwrap();
    for _ in 0..3 {
        assert_eq!(
            read_error(&mut br).await.to_string(),
            "failed to decrypt SecretConnection"
        );
    }
    // The receive nonce did not move: one handshake frame was read.
    assert_eq!(format!("{br:?}"), "SecretReader { nonce: 1, .. }");
}

/// The handshake future over a TCP stream is `Send`, so the switch can
/// spawn the dials and accepts that run it. The `cargo-fuzz` nightly job
/// checks this on new rustc releases: nightly rustc 2026-12-17 could not
/// prove `Send` while the key exchange read through `Plain(&mut rd)`.
#[test]
fn handshake_future_is_send() {
    fn assert_send<T: Send>(_: &T) {}
    fn check(stream: tokio::net::TcpStream, node_key: &NodeKey) {
        assert_send(&SecretConnection::handshake(stream, node_key));
    }
    // The check is at compile time: `check` is never called.
    let _ = check;
}
