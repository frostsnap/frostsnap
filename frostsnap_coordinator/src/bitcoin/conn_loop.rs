//! The connection loop: keeps a session to the preferred enabled Electrum server.
//!
//! Its only input is the [`Desired`] watch. Every await below is that watch, or is raced against
//! it, or ends when it says the session is no longer wanted, so whatever the loop is doing, a
//! change of mind reaches it. Nothing else talks to the loop: probing a server, trusting a
//! certificate and installing the status sink are done by the caller against shared state.
use anyhow::anyhow;
use bdk_chain::bitcoin::BlockHash;
use bdk_electrum_streaming::{
    electrum_streaming_client::request, AsyncReceiver, AsyncState, Update,
};
use futures::{channel::mpsc, pin_mut, select, select_biased, Future, FutureExt};
use std::time::Duration;
use tokio::sync::watch;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use crate::settings::ElectrumEnabled;

use super::{
    chain_sync::{Desired, ElectrumConfig, KeychainClient, ReconnectRequest},
    status_tracker::{ConnPhase, SharedStatus},
    tofu::{connection::Conn, trusted_certs::TrustStore, verifier::TofuError},
    wallet::KeychainId,
};

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const RECONNECT_DELAY: Duration = Duration::from_secs(2);
const PING_DELAY: Duration = Duration::from_secs(21);
const PING_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug)]
pub(super) struct ConnectedTo {
    pub(super) url: String,
    pub(super) on_backup: bool,
}

/// Whether `config` means the session on `connected_url` must end. A session survives changes to
/// the other slot (e.g. toggling the backup while on the primary).
pub(super) fn reconnect_needed(
    on_backup: bool,
    connected_url: &str,
    config: &ElectrumConfig,
) -> bool {
    match config.enabled {
        ElectrumEnabled::None => true,
        ElectrumEnabled::PrimaryOnly if on_backup => true,
        _ => {
            let current_url = if on_backup {
                &config.backup
            } else {
                &config.primary
            };
            connected_url != current_url
        }
    }
}

pub(super) fn connection_error_message(err: &TofuError) -> String {
    match err {
        TofuError::Other(err) => format!("{err:#}"),
        TofuError::NotTrusted(_) => err.to_string(),
    }
}

enum Raced<T> {
    Done(T),
    Changed,
    Closed,
}

async fn unless_desired_changes<T>(
    desired: &mut watch::Receiver<Desired>,
    fut: impl Future<Output = T>,
) -> Raced<T> {
    let fut = fut.fuse();
    pin_mut!(fut);
    select_biased! {
        res = desired.changed().fuse() => match res {
            Ok(()) => Raced::Changed,
            Err(_) => Raced::Closed,
        },
        out = fut => Raced::Done(out),
    }
}

enum SessionEnd {
    /// The server stopped serving us after a good connect; prefer the other one next.
    Failed,
    NoLongerWanted,
    Closed,
}

pub(super) struct ConnLoop {
    pub(super) genesis_hash: BlockHash,
    pub(super) desired: watch::Receiver<Desired>,
    pub(super) status: SharedStatus,
    pub(super) trust: TrustStore,
    pub(super) client: KeychainClient,
    pub(super) client_recv: AsyncReceiver<KeychainId>,
    pub(super) update_sender: mpsc::UnboundedSender<Update<KeychainId>>,
    pub(super) electrum_state: AsyncState<KeychainId>,
}

impl ConnLoop {
    /// Runs until every `ChainClient` is gone.
    pub(super) async fn run(mut self) {
        let mut prefer_backup = false;
        let mut generation = ReconnectRequest::default().generation;
        loop {
            let desired = self.desired.borrow_and_update().clone();
            if desired.reconnect.generation != generation {
                generation = desired.reconnect.generation;
                if let Some(backup) = desired.reconnect.prefer_backup {
                    prefer_backup = backup;
                }
            }

            if !desired.should_connect() {
                self.status.set_phase(ConnPhase::Idle);
                if self.desired.changed().await.is_err() {
                    return;
                }
                continue;
            }

            let attempt = try_connect(
                self.genesis_hash,
                &desired.config,
                std::mem::take(&mut prefer_backup),
                &self.trust,
                &self.status,
            );
            let (conn, server) = match unless_desired_changes(&mut self.desired, attempt).await {
                Raced::Done(Some(connected)) => connected,
                Raced::Done(None) => {
                    if self.back_off().await.is_err() {
                        return;
                    }
                    continue;
                }
                Raced::Changed => continue,
                Raced::Closed => return,
            };

            match self.serve(conn, &server, generation).await {
                SessionEnd::Closed => return,
                SessionEnd::NoLongerWanted => {}
                SessionEnd::Failed => {
                    prefer_backup = !server.on_backup;
                    if self.back_off().await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    async fn back_off(&mut self) -> Result<(), ()> {
        self.status.set_disconnected();
        match unless_desired_changes(&mut self.desired, tokio::time::sleep(RECONNECT_DELAY)).await {
            Raced::Closed => Err(()),
            Raced::Done(()) | Raced::Changed => Ok(()),
        }
    }

    async fn serve(&mut self, mut conn: Conn, server: &ConnectedTo, generation: u64) -> SessionEnd {
        let Self {
            desired,
            status,
            client,
            client_recv,
            electrum_state,
            update_sender,
            ..
        } = self;

        let end = {
            let session =
                run_connection(&mut conn, electrum_state, client_recv, update_sender).fuse();
            let keepalive = keepalive(client).fuse();
            let unwanted = desired
                .wait_for(|d| {
                    !d.should_connect()
                        || d.reconnect.generation != generation
                        || reconnect_needed(server.on_backup, &server.url, &d.config)
                })
                .map(|res| res.is_ok())
                .fuse();
            pin_mut!(session, keepalive, unwanted);
            select_biased! {
                still_open = unwanted => if still_open {
                    tracing::info!(url = server.url, "Leaving the server: no longer wanted");
                    SessionEnd::NoLongerWanted
                } else {
                    SessionEnd::Closed
                },
                err = keepalive => {
                    tracing::error!(error = format!("{err:#}"), "Failed to keep connection alive");
                    SessionEnd::Failed
                },
                err = session => {
                    tracing::warn!(error = format!("{err:#}"), "Connection service failed");
                    SessionEnd::Failed
                },
            }
        };

        // Dropped rather than shut down: a TLS close can stall on a peer that stops reading,
        // and nothing may stand between the loop and the watch.
        drop(conn);
        if matches!(end, SessionEnd::Closed) {
            return end;
        }
        if desired.borrow().should_connect() {
            status.set_disconnected();
        } else {
            status.set_phase(ConnPhase::Idle);
        }
        end
    }
}

pub(super) async fn try_connect(
    genesis_hash: BlockHash,
    config: &ElectrumConfig,
    prefer_backup: bool,
    trust: &TrustStore,
    status: &SharedStatus,
) -> Option<(Conn, ConnectedTo)> {
    let urls_to_try: Vec<(bool, &String)> = match config.enabled {
        ElectrumEnabled::All if prefer_backup => {
            vec![(true, &config.backup), (false, &config.primary)]
        }
        ElectrumEnabled::All => vec![(false, &config.primary), (true, &config.backup)],
        ElectrumEnabled::PrimaryOnly => vec![(false, &config.primary)],
        ElectrumEnabled::None => return None,
    };
    let certificates = trust.snapshot();

    for (is_backup, url) in urls_to_try {
        status.set_phase(ConnPhase::Connecting {
            on_backup: is_backup,
        });
        tracing::info!("Connecting to {}.", url);

        match Conn::new(genesis_hash, url, CONNECT_TIMEOUT, &certificates).await {
            Ok(conn) => {
                status.set_phase(ConnPhase::Connected {
                    on_backup: is_backup,
                    url: url.clone(),
                });
                tracing::info!("Connection established with {}.", url);
                return Some((
                    conn,
                    ConnectedTo {
                        url: url.clone(),
                        on_backup: is_backup,
                    },
                ));
            }
            Err(err) => {
                tracing::error!(
                    err = connection_error_message(&err),
                    url,
                    "failed to connect",
                );
            }
        }
    }

    tracing::error!(
        reconnecting_in_secs = RECONNECT_DELAY.as_secs_f32(),
        "Failed to connect to all Electrum servers"
    );
    None
}

async fn keepalive(client: &KeychainClient) -> anyhow::Error {
    loop {
        tokio::time::sleep(PING_DELAY).await;

        let req_fut = client.send_request(request::Ping).fuse();
        let req_timeout_fut = tokio::time::sleep(PING_TIMEOUT).fuse();
        pin_mut!(req_fut);
        pin_mut!(req_timeout_fut);
        select! {
            result = req_fut => {
                if let Err(err) = result {
                    return err;
                }
                tracing::trace!("Received pong from server");
            },
            _ = req_timeout_fut => {
                return anyhow!("Timeout waiting for pong");
            },
        }
    }
}

/// Every end is a failure: the loop holds a `KeychainClient`, so the request channel outlives
/// the session, and the only other end is the server closing it.
async fn run_connection(
    conn: &mut Conn,
    state: &mut AsyncState<KeychainId>,
    client_recv: &mut AsyncReceiver<KeychainId>,
    update_sender: &mut mpsc::UnboundedSender<Update<KeychainId>>,
) -> anyhow::Error {
    let conn_result = match conn {
        Conn::Tcp((read_half, write_half)) => {
            bdk_electrum_streaming::run_async(
                state,
                update_sender,
                client_recv,
                read_half.compat(),
                write_half.compat_write(),
            )
            .await
        }
        Conn::Ssl((read_half, write_half)) => {
            bdk_electrum_streaming::run_async(
                state,
                update_sender,
                client_recv,
                read_half.compat(),
                write_half.compat_write(),
            )
            .await
        }
    };
    match conn_result {
        Ok(()) => anyhow!("the server closed the session"),
        Err(err) => err,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::bitcoin::tofu::trusted_certs::TrustedCertificates;
    use crate::bitcoin::tofu::verifier::UntrustedCertificate;
    use crate::persist::Persisted;
    use bdk_chain::bitcoin::{consensus, constants, params::Params, Network};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn ordinary_connection_errors_include_their_cause_chain() {
        let err =
            anyhow::Error::msg("Connection refused").context("connecting to tcp://127.0.0.1:1");
        let err = TofuError::Other(err);

        assert_eq!(
            connection_error_message(&err),
            "connecting to tcp://127.0.0.1:1: Connection refused"
        );
    }

    #[test]
    fn trust_decision_errors_keep_their_specialized_message() {
        let err = TofuError::NotTrusted(Box::new(UntrustedCertificate {
            fingerprint: "00".into(),
            server_url: "ssl://electrum.example:50002".into(),
            is_changed: false,
            old_fingerprint: None,
            certificate_der: vec![],
            valid_for_names: None,
        }));

        assert_eq!(
            connection_error_message(&err),
            "Untrusted certificate for ssl://electrum.example:50002"
        );
    }

    pub(crate) fn signet_genesis() -> BlockHash {
        constants::genesis_block(Params::new(Network::Signet)).block_hash()
    }

    pub(crate) fn signet_trust_store() -> TrustStore {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        let certificates = Persisted::<TrustedCertificates>::new(&mut db, Network::Signet).unwrap();
        TrustStore::new(certificates)
    }

    /// A url that always refuses fast (a port we bound then immediately freed).
    pub(crate) async fn refused_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        format!("tcp://{addr}")
    }

    /// A server that accepts connections and never replies, so connecting to it takes the whole
    /// `CONNECT_TIMEOUT`.
    pub(crate) async fn spawn_hanging_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        format!("tcp://{addr}")
    }

    /// A fake signet electrum server that passes the connectivity check and then holds the
    /// connection open, answering nothing else. Returns its url and how many connections it has
    /// accepted.
    pub(crate) async fn spawn_counting_signet_server() -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        tokio::spawn({
            let accepted = accepted.clone();
            async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    accepted.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        if !answer_the_connectivity_check(&mut sock).await {
                            return;
                        }
                        let mut sink = [0u8; 1024];
                        while let Ok(n) = sock.read(&mut sink).await {
                            if n == 0 {
                                return;
                            }
                        }
                    });
                }
            }
        });
        (format!("tcp://{addr}"), accepted)
    }

    /// A fake signet electrum server that passes the connectivity check and then closes the
    /// connection. Returns its url and when it accepted each connection.
    pub(crate) async fn spawn_closing_signet_server() -> (String, Arc<Mutex<Vec<Instant>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn({
            let accepted = accepted.clone();
            async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    accepted.lock().unwrap().push(Instant::now());
                    tokio::spawn(async move {
                        answer_the_connectivity_check(&mut sock).await;
                    });
                }
            }
        });
        (format!("tcp://{addr}"), accepted)
    }

    /// What a fake server does with a broadcast it receives.
    #[derive(Clone, Copy)]
    pub(crate) enum OnBroadcast {
        Accept,
        /// Close the connection without answering.
        HangUp,
        /// Answer with a JSON-RPC error giving this reason.
        Refuse(&'static str),
    }

    /// A fake signet electrum server that passes the connectivity check, holds the session open,
    /// and accepts every broadcast. Returns its url and the broadcast requests it has received.
    pub(crate) async fn spawn_broadcast_recording_signet_server(
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        spawn_broadcast_handling_signet_server(OnBroadcast::Accept).await
    }

    /// As [`spawn_broadcast_recording_signet_server`], but does `on_broadcast` with each one.
    pub(crate) async fn spawn_broadcast_handling_signet_server(
        on_broadcast: OnBroadcast,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let broadcasts = Arc::new(Mutex::new(Vec::new()));
        tokio::spawn({
            let broadcasts = broadcasts.clone();
            async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let broadcasts = broadcasts.clone();
                    tokio::spawn(async move {
                        while let Some((req, id)) = read_request(&mut sock).await {
                            let answered = if req.contains("blockchain.block.header") {
                                let header = format!("\"{}\"", signet_genesis_header_hex());
                                reply(&mut sock, &id, &header).await
                            } else if req.contains("blockchain.transaction.broadcast") {
                                broadcasts.lock().unwrap().push(req);
                                match on_broadcast {
                                    OnBroadcast::Accept => {
                                        let txid = format!("\"{}\"", "00".repeat(32));
                                        reply(&mut sock, &id, &txid).await
                                    }
                                    OnBroadcast::HangUp => return,
                                    OnBroadcast::Refuse(reason) => {
                                        reply_error(&mut sock, &id, reason).await
                                    }
                                }
                            } else {
                                continue;
                            };
                            if !answered {
                                return;
                            }
                        }
                    });
                }
            }
        });
        (format!("tcp://{addr}"), broadcasts)
    }

    async fn answer_the_connectivity_check(sock: &mut tokio::net::TcpStream) -> bool {
        let Some((_, id)) = read_request(sock).await else {
            return false;
        };
        reply(sock, &id, &format!("\"{}\"", signet_genesis_header_hex())).await
    }

    fn signet_genesis_header_hex() -> String {
        consensus::encode::serialize_hex(
            &constants::genesis_block(Params::new(Network::Signet)).header,
        )
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<(String, String)> {
        let mut buf = Vec::new();
        let mut b = [0u8; 1];
        loop {
            match sock.read(&mut b).await {
                Ok(0) | Err(_) => return None,
                Ok(_) => {}
            }
            if b[0] == b'\n' {
                break;
            }
            buf.push(b[0]);
        }
        let req = String::from_utf8_lossy(&buf).into_owned();
        let id = req
            .split("\"id\":")
            .nth(1)
            .and_then(|t| {
                t.trim_start()
                    .split(|c: char| !c.is_ascii_digit())
                    .find(|s| !s.is_empty())
            })
            .unwrap_or("0")
            .to_string();
        Some((req, id))
    }

    async fn reply(sock: &mut tokio::net::TcpStream, id: &str, result: &str) -> bool {
        respond(
            sock,
            &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{result}}}\n"),
        )
        .await
    }

    async fn reply_error(sock: &mut tokio::net::TcpStream, id: &str, reason: &str) -> bool {
        let error = format!("{{\"code\":1,\"message\":\"{reason}\"}}");
        respond(
            sock,
            &format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{error}}}\n"),
        )
        .await
    }

    async fn respond(sock: &mut tokio::net::TcpStream, line: &str) -> bool {
        sock.write_all(line.as_bytes()).await.is_ok() && sock.flush().await.is_ok()
    }

    pub(crate) async fn spawn_fake_signet_server() -> String {
        spawn_counting_signet_server().await.0
    }

    fn cfg(enabled: ElectrumEnabled, primary: &str, backup: &str) -> ElectrumConfig {
        ElectrumConfig {
            enabled,
            primary: primary.into(),
            backup: backup.into(),
        }
    }

    fn status_for(config: &ElectrumConfig) -> SharedStatus {
        SharedStatus::new(watch::channel(Desired::new(config.clone())).1)
    }

    #[test]
    fn reconnect_needed_only_when_current_server_is_affected() {
        use ElectrumEnabled::{All, None, PrimaryOnly};
        let (p, b) = ("tcp://p:1", "tcp://b:1");

        // On the primary: changes to the backup slot leave it alone.
        assert!(!reconnect_needed(false, p, &cfg(All, p, b)));
        assert!(!reconnect_needed(false, p, &cfg(PrimaryOnly, p, b)));
        assert!(!reconnect_needed(false, p, &cfg(All, p, "tcp://b:2")));
        assert!(reconnect_needed(false, p, &cfg(None, p, b)));
        assert!(reconnect_needed(false, p, &cfg(All, "tcp://p:2", b)));

        // On the backup (only reachable with All): symmetric.
        assert!(!reconnect_needed(true, b, &cfg(All, p, b)));
        assert!(!reconnect_needed(true, b, &cfg(All, "tcp://p:2", b)));
        assert!(reconnect_needed(true, b, &cfg(PrimaryOnly, p, b)));
        assert!(reconnect_needed(true, b, &cfg(All, p, "tcp://b:2")));
        assert!(reconnect_needed(true, b, &cfg(None, p, b)));
    }

    /// musdom's bug: a broken primary must not stop the failover to a working backup.
    #[tokio::test]
    async fn try_connect_fails_over_to_backup_when_primary_broken() {
        let config = cfg(
            ElectrumEnabled::All,
            &refused_url().await,
            &spawn_fake_signet_server().await,
        );
        let (_conn, server) = try_connect(
            signet_genesis(),
            &config,
            false,
            &signet_trust_store(),
            &status_for(&config),
        )
        .await
        .expect("should fail over to the working backup");
        assert!(server.on_backup);
    }

    /// adam's bug: after a session failure the loop prefers the other server, and the attempt
    /// must honour that even though the failed server would still connect.
    #[tokio::test]
    async fn preferring_the_backup_tries_it_first() {
        let backup = spawn_fake_signet_server().await;
        let config = cfg(
            ElectrumEnabled::All,
            &spawn_fake_signet_server().await,
            &backup,
        );
        let (_conn, server) = try_connect(
            signet_genesis(),
            &config,
            true,
            &signet_trust_store(),
            &status_for(&config),
        )
        .await
        .expect("should connect");
        assert_eq!(server.url, backup);
    }

    #[tokio::test]
    async fn primary_only_never_tries_the_backup() {
        let config = cfg(
            ElectrumEnabled::PrimaryOnly,
            &refused_url().await,
            &spawn_fake_signet_server().await,
        );
        assert!(try_connect(
            signet_genesis(),
            &config,
            true,
            &signet_trust_store(),
            &status_for(&config),
        )
        .await
        .is_none());
    }
}
