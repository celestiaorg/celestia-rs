//! `mockhsm-connector <priv_validator_key.json> <port> <key-id>`
//!
//! Starts the `yubihsm` crate's MockHSM, imports the Ed25519 consensus key
//! from a CometBFT `priv_validator_key.json` as asymmetric key `<key-id>`
//! (authenticated with the factory default auth key 1 / "password", as a
//! new YubiHSM 2), and serves it on `127.0.0.1:<port>` with the
//! yubihsm-connector HTTP protocol until killed.

use std::process::ExitCode;

use base64::Engine as _;
use yubihsm::{
    Capability, Client, Connector, Credentials, Domain,
    asymmetric::Algorithm,
    connector::{HttpConfig, http::Server},
    object,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mockhsm-connector: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [key_file, port, key_id] = args.as_slice() else {
        return Err("usage: mockhsm-connector <priv_validator_key.json> <port> <key-id>".into());
    };
    let port: u16 = port.parse().map_err(|e| format!("port: {e}"))?;
    let key_id: object::Id = key_id.parse().map_err(|e| format!("key id: {e}"))?;

    let json: serde_json::Value = serde_json::from_slice(
        &std::fs::read(key_file).map_err(|e| format!("read {key_file}: {e}"))?,
    )
    .map_err(|e| format!("parse {key_file}: {e}"))?;
    if json["priv_key"]["type"] != "tendermint/PrivKeyEd25519" {
        return Err(format!("{key_file}: not an Ed25519 key"));
    }
    let keypair = base64::engine::general_purpose::STANDARD
        .decode(json["priv_key"]["value"].as_str().unwrap_or_default())
        .map_err(|e| format!("{key_file}: priv_key: {e}"))?;
    if keypair.len() != 64 {
        return Err(format!(
            "{key_file}: priv_key is {} bytes, not 64",
            keypair.len()
        ));
    }

    let connector = Connector::mockhsm();
    let client = Client::open(connector.clone(), Credentials::default(), true)
        .map_err(|e| format!("open MockHSM: {e}"))?;
    client
        .put_asymmetric_key(
            key_id,
            "celestia-rs e2e".into(),
            Domain::all(),
            Capability::SIGN_EDDSA,
            Algorithm::Ed25519,
            &keypair[..32],
        )
        .map_err(|e| format!("import key: {e}"))?;
    // The MockHSM has one session slot per client; free it for tmkms.
    drop(client);

    let config = HttpConfig {
        addr: "127.0.0.1".into(),
        port,
        timeout_ms: 5_000,
    };
    let server = Server::new(&config, connector).map_err(|e| format!("listen: {e}"))?;
    eprintln!("mockhsm-connector: serving key {key_id} on 127.0.0.1:{port}");
    server.run().map_err(|e| format!("serve: {e}"))
}
