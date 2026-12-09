use bdk_chain::bitcoin::{self, constants, params::Params};
use bdk_electrum_streaming::electrum_streaming_client as client;
use client::{request, RawNotificationOrResponse, Request};
use frostsnap_coordinator::bitcoin::chain_sync;
use frostsnap_coordinator::bitcoin::tofu::connection::Conn;
use frostsnap_coordinator::bitcoin::tofu::trusted_certs::TrustedCertificates;
use frostsnap_coordinator::bitcoin::tofu::verifier::TofuError;
use frostsnap_coordinator::persist::Persisted;
use futures::StreamExt;
use rustls_pki_types::ServerName;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_util::compat::TokioAsyncReadCompatExt;

async fn subscribe_headers<R, W>(rh: R, mut wh: W) -> u32
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let req_id = 1;
    let req = client::RawRequest::from_request(req_id, request::HeadersSubscribe);
    client::io::tokio_write(&mut wh, req).await.unwrap();
    let mut reader = client::io::ReadStreamer::new(futures::io::BufReader::new(rh.compat()));
    loop {
        let incoming = tokio::time::timeout(Duration::from_secs(30), reader.next())
            .await
            .expect("headers.subscribe timed out")
            .expect("server closed the connection")
            .expect("unreadable message");
        if let RawNotificationOrResponse::Response(resp) = incoming {
            assert_eq!(resp.id, req_id);
            let value = resp.result.expect("headers.subscribe errored");
            let tip: <request::HeadersSubscribe as Request>::Response =
                client::serde_json::from_value(value).unwrap();
            return tip.height;
        }
    }
}

async fn assert_mainnet_default_connects(url: &str) {
    let network = bitcoin::Network::Bitcoin;
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    let mut trusted_certs = Persisted::<TrustedCertificates>::new(&mut db, network).unwrap();
    let genesis_hash = constants::genesis_block(Params::new(network)).block_hash();

    let conn = match Conn::new(
        genesis_hash,
        url,
        Duration::from_secs(30),
        &mut trusted_certs,
    )
    .await
    {
        Ok(conn) => conn,
        Err(TofuError::NotTrusted(cert)) => panic!(
            "{url} would prompt to trust certificate {}",
            cert.fingerprint
        ),
        Err(TofuError::Other(e)) => panic!("{url} failed to connect: {e:?}"),
    };

    let height = match conn {
        Conn::Tcp((rh, wh)) => subscribe_headers(rh, wh).await,
        Conn::Ssl((rh, wh)) => subscribe_headers(rh, wh).await,
    };
    assert!(height > 0, "{url} reported tip height {height}");
}

#[tokio::test]
async fn mainnet_default_primary_connects() {
    assert_mainnet_default_connects(chain_sync::default_electrum_server(
        bitcoin::Network::Bitcoin,
    ))
    .await;
}

#[tokio::test]
async fn mainnet_default_backup_connects() {
    assert_mainnet_default_connects(chain_sync::default_backup_electrum_server(
        bitcoin::Network::Bitcoin,
    ))
    .await;
}

#[tokio::test]
async fn test_emzy_electrum_server() {
    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth();

    let addr = "electrum.emzy.de:50002";
    let stream = match TcpStream::connect(addr).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Skipping test - could not connect to {}: {:?}", addr, e);
            return;
        }
    };

    let connector = TlsConnector::from(Arc::new(config));
    let dnsname = ServerName::try_from("electrum.emzy.de").unwrap();

    match connector.connect(dnsname, stream).await {
        Ok(_) => {
            println!(
                "Successfully connected to {} (note: would need certificate in store)",
                addr
            );
        }
        Err(e) => {
            println!(
                "Expected failure - Emzy's self-signed cert not in our store: {:?}",
                e
            );
        }
    }
}
