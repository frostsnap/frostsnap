//! Coin control as Dart drives it: the coin list, and freezing a coin so the wallet never spends it
//! on its own. Which coins one send spends is part of the send being built — see
//! [`super::transaction::BuildTxState::set_selected_coins`].

use bitcoin::OutPoint;
use flutter_rust_bridge::frb;
use frostsnap_coordinator::bitcoin::coins as coord_coins;
use frostsnap_core::{tweak::Keychain, MasterAppkey};

use super::super_wallet::SuperWallet;

/// One unspent coin of a wallet, as the coin list shows it.
///
/// A plain value on the Dart side: the outpoint is the only part the bridge cannot copy, and
/// holding it in an opaque wrapper would make every field read a call into Rust.
#[derive(Debug, Clone)]
#[frb(non_opaque, type_64bit_int)]
pub struct Coin {
    pub outpoint: OutPoint,
    pub value: u64,
    /// The address the coin was paid to, formatted for the wallet's network.
    pub address: String,
    pub is_change: bool,
    /// The coin's index on its keychain: the receive address number, or the change number.
    pub derivation_index: u32,
    /// `None` while the coin's transaction is unconfirmed.
    pub confirmation_height: Option<u32>,
    /// Unix time of the confirming block; `None` while unconfirmed.
    pub confirmation_time: Option<u64>,
    /// Never spent by the wallet on its own, and refused if a send names it.
    pub frozen: bool,
    /// What the coin is called: its own label, else its address's if received, else its
    /// transaction's if change.
    pub label: Option<String>,
}

impl Coin {
    fn new(coin: coord_coins::Coin, label: Option<String>) -> Self {
        Self {
            outpoint: coin.outpoint,
            value: coin.value,
            address: coin.address.to_string(),
            is_change: coin.path.account_keychain.keychain == Keychain::Internal,
            derivation_index: coin.path.index.to_u32(),
            confirmation_height: coin.confirmation.as_ref().map(|c| c.height),
            confirmation_time: coin.confirmation.as_ref().map(|c| c.time),
            frozen: coin.frozen,
            label,
        }
    }
}

impl SuperWallet {
    /// Every unspent coin of the wallet, frozen or not: unconfirmed first, then newest first.
    #[frb(sync)]
    pub fn list_coins(&self, master_appkey: MasterAppkey) -> Vec<Coin> {
        let mut inner = self.inner.lock().unwrap();
        inner
            .list_coins(master_appkey)
            .into_iter()
            .map(|coin| {
                let label = inner.output_label(master_appkey, coin.outpoint);
                Coin::new(coin, label)
            })
            .collect()
    }

    /// Freeze a coin so the wallet never spends it on its own, or lift a freeze. Freezing is kept
    /// in this app's database only: it is not part of the key's backup, and another app holding
    /// the same key does not see it.
    ///
    /// A fresh [`super::super_wallet::TxState`] goes to the wallet's stream afterwards. Nothing on
    /// chain changed, but every view built on that stream — the coin list, the More menu's coin
    /// counts, the stranded-coins nudge — depends on which coins are frozen, and rebuilding on it
    /// is how they hear.
    ///
    /// `outpoint` is borrowed so the caller's [`Coin`] keeps it: the bridge moves an owned opaque
    /// argument out of Dart, which would leave a second tap on the same row holding nothing.
    #[frb(sync)]
    pub fn set_coin_frozen(
        &self,
        master_appkey: MasterAppkey,
        outpoint: &OutPoint,
        frozen: bool,
    ) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.set_coin_frozen(master_appkey, *outpoint, frozen)?;
        let wallet_streams = self.wallet_streams.lock().unwrap();
        if let Some(stream) = wallet_streams.get(&master_appkey) {
            if let Err(err) = stream.add(inner.list_transactions(master_appkey).into()) {
                tracing::error!(err = err.to_string(), "failed to push frozen-coin change");
            }
        }
        Ok(())
    }
}
