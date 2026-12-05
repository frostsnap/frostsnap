use crate::{
    channel::ChannelKeys,
    channel_runner::{
        decode_bincode, extract_e_tag, ChannelMessageDraft, ChannelRunner, ChannelRunnerEvent,
        ChannelRunnerHandle, SendOutcome,
    },
    EventId, PublicKey,
};
use anyhow::Result;
use frostsnap_coordinator::Sink;
use frostsnap_core::{
    coordinator::remote_keygen::{RemoteKeygenMessage, RemoteKeygenPayload},
    DeviceId,
};
use nostr_sdk::{Client, Keys, Kind};
use std::collections::BTreeMap;

pub const KIND_FROSTSNAP_KEYGEN_PROTOCOL: Kind = Kind::Custom(9002);

#[derive(Clone, Debug, bincode::Encode, bincode::Decode)]
pub struct KeygenProtocolMessage {
    pub from: DeviceId,
    pub payload: RemoteKeygenPayload,
}

pub struct ProtocolClient;

impl ProtocolClient {
    /// Start a dedicated protocol channel runner for a keygen session.
    ///
    /// `allowed_senders` maps each coordinator's nostr pubkey to the set of
    /// `DeviceId`s it is authorized to send messages as. Any inner event
    /// signed by a pubkey outside this map — or claiming a `from` not owned by
    /// its signer — is dropped.
    pub async fn run(
        client: Client,
        channel_keys: ChannelKeys,
        keygen_event_id: EventId,
        allowed_senders: BTreeMap<PublicKey, Vec<DeviceId>>,
        sink: impl Sink<RemoteKeygenMessage> + Clone + Sync,
    ) -> Result<ProtocolHandle> {
        // Protocol subchannel: no user profile publish. The dispatch
        // path takes caller-provided Keys per call, so the ephemeral
        // Keys stashed here are only there to satisfy
        // `ChannelRunner::run`'s "signing must be configured" invariant
        // — they are never used to sign anything.
        let ephemeral = nostr_sdk::Keys::generate();
        let (runner_handle, mut events) = ChannelRunner::new(channel_keys)
            .with_message_expiration(crate::keygen::KEYGEN_MESSAGE_TTL)
            .with_external_profile_fetch(false)
            .with_ephemeral_signing_keys(ephemeral)
            .run(client)
            .await?;
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let ChannelRunnerEvent::AppEvent { inner_event, ack } = event else {
                    continue;
                };
                if inner_event.kind == KIND_FROSTSNAP_KEYGEN_PROTOCOL {
                    if extract_e_tag(&inner_event) != Some(keygen_event_id) {
                        tracing::warn!(
                            event_id = %inner_event.id,
                            expected_keygen = %keygen_event_id,
                            "keygen protocol message missing or mismatched e-tag, dropping"
                        );
                    } else {
                        match decode_bincode::<KeygenProtocolMessage>(&inner_event) {
                            Ok(msg) => {
                                let signer: PublicKey = inner_event.pubkey.into();
                                if let Some(allowed) = allowed_senders.get(&signer) {
                                    if allowed.contains(&msg.from) {
                                        sink.send(RemoteKeygenMessage {
                                            from: msg.from,
                                            payload: msg.payload,
                                        });
                                    } else {
                                        tracing::warn!(
                                            event_id = %inner_event.id,
                                            signer = %signer,
                                            claimed_from = %msg.from,
                                            "keygen protocol message 'from' not owned by signer, dropping"
                                        );
                                    }
                                } else {
                                    tracing::warn!(
                                        event_id = %inner_event.id,
                                        signer = %signer,
                                        "keygen protocol message signed by non-participant, dropping"
                                    );
                                }
                            }
                            Err(e) => tracing::warn!(
                                event_id = %inner_event.id,
                                error = %e,
                                "failed to decode keygen protocol message"
                            ),
                        }
                    }
                }
                // Signal the dispatch ack after all handling — a local
                // `dispatch` caller only resolves once we're done with
                // this inner event. `None` for events arriving via the
                // relay subscription.
                if let Some(ack) = ack {
                    let _ = ack.send(());
                }
            }
        });
        Ok(ProtocolHandle {
            runner_handle,
            keygen_event_id,
        })
    }
}

#[derive(Clone)]
pub struct ProtocolHandle {
    runner_handle: ChannelRunnerHandle,
    keygen_event_id: EventId,
}

impl ProtocolHandle {
    pub async fn send_keygen_payload(
        &self,
        keys: &Keys,
        from: DeviceId,
        payload: RemoteKeygenPayload,
    ) -> Result<SendOutcome> {
        let msg = KeygenProtocolMessage { from, payload };
        let draft = ChannelMessageDraft::app(
            KIND_FROSTSNAP_KEYGEN_PROTOCOL,
            &msg,
            vec![self.keygen_event_id],
        )?;
        self.runner_handle.dispatch(keys, draft).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::ChannelSecret;
    use crate::channel_runner::send_prepared_message;
    use frostsnap_core::SessionHash;
    use nostr_relay_builder::prelude::MockRelay;
    use std::time::Duration;
    use tokio::sync::mpsc;

    #[derive(Clone)]
    struct ChannelSink(mpsc::Sender<RemoteKeygenMessage>);

    impl Sink<RemoteKeygenMessage> for ChannelSink {
        fn send(&self, msg: RemoteKeygenMessage) {
            let _ = self.0.try_send(msg);
        }
    }

    #[tokio::test]
    async fn protocol_client_rejects_missing_and_mismatched_e_tag() {
        let relay = MockRelay::run().await.unwrap();
        let url = relay.url().await;
        let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x55; 16]));
        let active_keygen_id = EventId([0xAA; 32]);
        let wrong_keygen_id = EventId([0xBB; 32]);

        let sender_keys = Keys::generate();
        let sender_pk: PublicKey = sender_keys.public_key().into();
        let device_id = DeviceId([0x02; 33]);
        let allowed_senders = BTreeMap::from([(sender_pk, vec![device_id])]);

        let receiver_client = Client::builder().build();
        receiver_client.add_relay(&url).await.unwrap();
        receiver_client.connect().await;

        let (tx, mut rx) = mpsc::channel(16);
        let _handle = ProtocolClient::run(
            receiver_client,
            channel_keys.clone(),
            active_keygen_id,
            allowed_senders,
            ChannelSink(tx),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;

        let sender_client = Client::builder().build();
        sender_client.add_relay(&url).await.unwrap();
        sender_client.connect().await;

        let send = |hash: SessionHash, e_tags: Vec<EventId>| {
            let sender_client = &sender_client;
            let sender_keys = &sender_keys;
            let channel_keys = &channel_keys;
            async move {
                let msg = KeygenProtocolMessage {
                    from: device_id,
                    payload: RemoteKeygenPayload::Ack(hash),
                };
                let inner = ChannelMessageDraft::app(KIND_FROSTSNAP_KEYGEN_PROTOCOL, &msg, e_tags)
                    .unwrap()
                    .prepare(sender_keys)
                    .await
                    .unwrap();
                let out = send_prepared_message(sender_client, channel_keys, inner, None)
                    .await
                    .unwrap();
                assert!(!out.success.is_empty());
            }
        };
        async fn next(rx: &mut mpsc::Receiver<RemoteKeygenMessage>) -> RemoteKeygenPayload {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("timed out waiting for a protocol message")
                .expect("sink closed")
                .payload
        }

        // A valid warmup first, so the bad messages below arrive live and in order.
        let hash_warmup = SessionHash([0x00; 32]);
        send(hash_warmup, vec![active_keygen_id]).await;
        assert_eq!(next(&mut rx).await, RemoteKeygenPayload::Ack(hash_warmup));

        let hash_missing = SessionHash([0x01; 32]);
        let hash_wrong = SessionHash([0x02; 32]);
        let hash_valid = SessionHash([0x03; 32]);
        send(hash_missing, vec![]).await;
        send(hash_wrong, vec![wrong_keygen_id]).await;
        send(hash_valid, vec![active_keygen_id]).await;

        assert_eq!(
            next(&mut rx).await,
            RemoteKeygenPayload::Ack(hash_valid),
            "messages with missing or mismatched e-tag must be dropped"
        );
        assert!(rx.try_recv().is_err());
    }
}
