//! Lockt escrow.
//!
//! A seller creates a safe-pay link for one item at one price. A buyer pays it, and the
//! money is locked in this contract until one of these happens:
//!
//! - the buyer confirms they received it (paid to the seller),
//! - the buyer stays silent until the confirm window ends (paid to the seller),
//! - the seller never marks it shipped by the ship-by deadline (refunded to the buyer),
//! - the seller cancels before shipping (refunded to the buyer),
//! - the buyer disputes inside the confirm window, and the arbiter decides.
//!
//! Money can only ever leave a link to that link's buyer, its seller, or (on a sale that
//! completes) the platform fee address. See `contracts/escrow/DESIGN.md`.

#![no_std]

use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, token, Address, BytesN,
    Env,
};

/// Basis points in 100%.
const BPS: i128 = 10_000;
/// The platform fee can never be set above 5%.
pub const MAX_FEE_BPS: u32 = 500;

/// Window bounds. The minimum is short so the time-based paths can be shown live on
/// testnet; production would raise the confirm minimum to at least 24 hours.
pub const MIN_WINDOW_SECS: u64 = 60;
pub const MAX_SHIP_WINDOW_SECS: u64 = 30 * 24 * 60 * 60;
pub const MAX_CONFIRM_WINDOW_SECS: u64 = 14 * 24 * 60 * 60;

/// Ledgers close roughly every 5 seconds.
const DAY_IN_LEDGERS: u32 = 17_280;
const TTL_EXTEND_TO: u32 = 60 * DAY_IN_LEDGERS;
const TTL_THRESHOLD: u32 = TTL_EXTEND_TO - DAY_IN_LEDGERS;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    InvalidAmount = 1,
    InvalidWindow = 2,
    AssetNotAllowed = 3,
    LinkNotFound = 4,
    InvalidState = 5,
    SellerCannotPay = 6,
    ArbiterCannotTrade = 7,
    ShipDeadlinePassed = 8,
    ShipDeadlineNotPassed = 9,
    ConfirmWindowOver = 10,
    ConfirmWindowNotOver = 11,
    InvalidFee = 12,
}

#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Status {
    /// Created by the seller, waiting for a buyer to pay.
    Open,
    /// The buyer paid; the money is locked; the seller must ship before the ship-by deadline.
    Paid,
    /// The seller marked it shipped; the buyer's confirm window is running.
    Shipped,
    /// The buyer raised a problem inside the confirm window; only the arbiter can settle it.
    Disputed,
    /// Terminal: the seller was paid (minus the platform fee).
    Released,
    /// Terminal: the buyer got the full amount back.
    Refunded,
    /// Terminal: the seller withdrew the link before anyone paid.
    Cancelled,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Link {
    pub seller: Address,
    /// Set when the link is paid.
    pub buyer: Option<Address>,
    pub asset: Address,
    pub amount: i128,
    /// Platform fee, fixed when the link is created so it can't be raised on a live sale.
    pub fee_bps: u32,
    /// How long the seller has to ship, counted from payment.
    pub ship_window: u64,
    /// How long the buyer has to confirm or dispute, counted from shipping.
    pub confirm_window: u64,
    /// Hash of the off-chain listing (title, photo, size). Lets the app prove the item
    /// shown to the buyer is the one the seller created, without storing it on-chain.
    pub item_ref: BytesN<32>,
    pub status: Status,
    pub created_at: u64,
    /// Zero until paid.
    pub paid_at: u64,
    /// Zero until shipped.
    pub shipped_at: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub admin: Address,
    pub arbiter: Address,
    pub fee_to: Address,
    pub fee_bps: u32,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Config,
    NextId,
    Asset(Address),
    Link(u64),
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkCreated {
    #[topic]
    pub link_id: u64,
    pub seller: Address,
    pub asset: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LinkPaid {
    #[topic]
    pub link_id: u64,
    pub buyer: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusChanged {
    #[topic]
    pub link_id: u64,
    pub status: Status,
    /// What the seller received on release (amount minus fee). Zero otherwise.
    pub to_seller: i128,
    /// What the platform received on release. Zero otherwise.
    pub fee: i128,
    /// What the buyer got back on a refund. Zero otherwise.
    pub to_buyer: i128,
}

#[contract]
pub struct Escrow;

#[contractimpl]
impl Escrow {
    pub fn __constructor(env: Env, admin: Address, arbiter: Address, fee_to: Address, fee_bps: u32) {
        if fee_bps > MAX_FEE_BPS {
            panic!("fee too high");
        }
        env.storage().instance().set(&DataKey::Config, &Config { admin, arbiter, fee_to, fee_bps });
        env.storage().instance().set(&DataKey::NextId, &0u64);
    }

    // ---- Admin ----

    /// Allow or block an asset (e.g. USDC, a naira stablecoin) for new links. Blocking
    /// never traps money: links already paid in it settle as normal.
    pub fn set_asset(env: Env, asset: Address, allowed: bool) {
        Self::config(&env).admin.require_auth();
        if allowed {
            env.storage().instance().set(&DataKey::Asset(asset), &true);
        } else {
            env.storage().instance().remove(&DataKey::Asset(asset));
        }
    }

    /// Change the arbiter, fee address or fee. The new fee applies to new links only.
    pub fn set_config(env: Env, arbiter: Address, fee_to: Address, fee_bps: u32) -> Result<(), Error> {
        let mut config = Self::config(&env);
        config.admin.require_auth();
        if fee_bps > MAX_FEE_BPS {
            return Err(Error::InvalidFee);
        }
        config.arbiter = arbiter;
        config.fee_to = fee_to;
        config.fee_bps = fee_bps;
        env.storage().instance().set(&DataKey::Config, &config);
        Ok(())
    }

    pub fn set_admin(env: Env, new_admin: Address) {
        let mut config = Self::config(&env);
        config.admin.require_auth();
        config.admin = new_admin;
        env.storage().instance().set(&DataKey::Config, &config);
    }

    // ---- Seller ----

    /// Create a safe-pay link. Returns its id, which goes in the URL.
    pub fn create_link(
        env: Env,
        seller: Address,
        asset: Address,
        amount: i128,
        ship_window: u64,
        confirm_window: u64,
        item_ref: BytesN<32>,
    ) -> Result<u64, Error> {
        seller.require_auth();
        let config = Self::config(&env);
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        if !(MIN_WINDOW_SECS..=MAX_SHIP_WINDOW_SECS).contains(&ship_window)
            || !(MIN_WINDOW_SECS..=MAX_CONFIRM_WINDOW_SECS).contains(&confirm_window)
        {
            return Err(Error::InvalidWindow);
        }
        if !Self::is_asset_allowed(env.clone(), asset.clone()) {
            return Err(Error::AssetNotAllowed);
        }
        if seller == config.arbiter {
            return Err(Error::ArbiterCannotTrade);
        }

        let id: u64 = env.storage().instance().get(&DataKey::NextId).unwrap_or(0);
        env.storage().instance().set(&DataKey::NextId, &(id + 1));

        let link = Link {
            seller: seller.clone(),
            buyer: None,
            asset: asset.clone(),
            amount,
            fee_bps: config.fee_bps,
            ship_window,
            confirm_window,
            item_ref,
            status: Status::Open,
            created_at: env.ledger().timestamp(),
            paid_at: 0,
            shipped_at: 0,
        };
        Self::save(&env, id, &link);
        LinkCreated { link_id: id, seller, asset, amount }.publish(&env);
        Ok(id)
    }

    /// Ship before the deadline. Starts the buyer's confirm window.
    pub fn mark_shipped(env: Env, link_id: u64) -> Result<(), Error> {
        let mut link = Self::load(&env, link_id)?;
        link.seller.require_auth();
        Self::expect(&link, Status::Paid)?;
        let now = env.ledger().timestamp();
        if now > Self::ship_deadline(&link) {
            return Err(Error::ShipDeadlinePassed);
        }
        link.shipped_at = now;
        Self::set_status(&env, link_id, &mut link, Status::Shipped, 0, 0, 0);
        Ok(())
    }

    /// Withdraw the link. Before payment it just closes; after payment (but before
    /// shipping) the buyer gets everything back.
    pub fn cancel(env: Env, link_id: u64) -> Result<(), Error> {
        let mut link = Self::load(&env, link_id)?;
        link.seller.require_auth();
        match link.status {
            Status::Open => {
                Self::set_status(&env, link_id, &mut link, Status::Cancelled, 0, 0, 0);
                Ok(())
            }
            Status::Paid => Self::refund(&env, link_id, &mut link),
            _ => Err(Error::InvalidState),
        }
    }

    // ---- Buyer ----

    /// Pay the link. The money moves from the buyer into this contract.
    pub fn pay(env: Env, link_id: u64, buyer: Address) -> Result<(), Error> {
        buyer.require_auth();
        let mut link = Self::load(&env, link_id)?;
        Self::expect(&link, Status::Open)?;
        if buyer == link.seller {
            return Err(Error::SellerCannotPay);
        }
        if buyer == Self::config(&env).arbiter {
            return Err(Error::ArbiterCannotTrade);
        }

        link.buyer = Some(buyer.clone());
        link.paid_at = env.ledger().timestamp();
        Self::set_status(&env, link_id, &mut link, Status::Paid, 0, 0, 0);
        token::TokenClient::new(&env, &link.asset).transfer(
            &buyer,
            &env.current_contract_address(),
            &link.amount,
        );
        LinkPaid { link_id, buyer }.publish(&env);
        Ok(())
    }

    /// "I received it." Pays the seller now. Allowed before shipping too, for hand-overs
    /// in person.
    pub fn confirm(env: Env, link_id: u64) -> Result<(), Error> {
        let mut link = Self::load(&env, link_id)?;
        Self::buyer_of(&link)?.require_auth();
        match link.status {
            Status::Paid | Status::Shipped => Self::release(&env, link_id, &mut link),
            _ => Err(Error::InvalidState),
        }
    }

    /// "There's a problem." Freezes the money for the arbiter. Only inside the confirm window.
    pub fn dispute(env: Env, link_id: u64) -> Result<(), Error> {
        let mut link = Self::load(&env, link_id)?;
        Self::buyer_of(&link)?.require_auth();
        Self::expect(&link, Status::Shipped)?;
        if env.ledger().timestamp() >= Self::confirm_deadline(&link) {
            return Err(Error::ConfirmWindowOver);
        }
        Self::set_status(&env, link_id, &mut link, Status::Disputed, 0, 0, 0);
        Ok(())
    }

    // ---- Anyone (time-based) ----

    /// The buyer said nothing and the confirm window is over: pay the seller. Anyone can
    /// call this, so the seller can't be blocked by a silent buyer or a lazy platform.
    pub fn release_after_timeout(env: Env, link_id: u64) -> Result<(), Error> {
        let mut link = Self::load(&env, link_id)?;
        Self::expect(&link, Status::Shipped)?;
        if env.ledger().timestamp() < Self::confirm_deadline(&link) {
            return Err(Error::ConfirmWindowNotOver);
        }
        Self::release(&env, link_id, &mut link)
    }

    /// The seller never shipped by the deadline: refund the buyer. Anyone can call this;
    /// the money can only go to the buyer.
    pub fn refund_unshipped(env: Env, link_id: u64) -> Result<(), Error> {
        let mut link = Self::load(&env, link_id)?;
        Self::expect(&link, Status::Paid)?;
        if env.ledger().timestamp() <= Self::ship_deadline(&link) {
            return Err(Error::ShipDeadlineNotPassed);
        }
        Self::refund(&env, link_id, &mut link)
    }

    // ---- Arbiter ----

    /// Settle a dispute: pay the seller, or refund the buyer in full.
    pub fn resolve(env: Env, link_id: u64, pay_seller: bool) -> Result<(), Error> {
        let mut link = Self::load(&env, link_id)?;
        Self::config(&env).arbiter.require_auth();
        Self::expect(&link, Status::Disputed)?;
        if pay_seller {
            Self::release(&env, link_id, &mut link)
        } else {
            Self::refund(&env, link_id, &mut link)
        }
    }

    // ---- Reads ----

    pub fn get_link(env: Env, link_id: u64) -> Result<Link, Error> {
        Self::load(&env, link_id)
    }

    pub fn get_config(env: Env) -> Config {
        Self::config(&env)
    }

    pub fn is_asset_allowed(env: Env, asset: Address) -> bool {
        env.storage().instance().get(&DataKey::Asset(asset)).unwrap_or(false)
    }

    pub fn link_count(env: Env) -> u64 {
        env.storage().instance().get(&DataKey::NextId).unwrap_or(0)
    }

    /// Last moment the seller can mark it shipped (0 if not paid yet).
    pub fn ship_by(env: Env, link_id: u64) -> Result<u64, Error> {
        let link = Self::load(&env, link_id)?;
        Ok(if link.paid_at == 0 { 0 } else { Self::ship_deadline(&link) })
    }

    /// When the confirm window ends (0 if not shipped yet).
    pub fn confirm_by(env: Env, link_id: u64) -> Result<u64, Error> {
        let link = Self::load(&env, link_id)?;
        Ok(if link.shipped_at == 0 { 0 } else { Self::confirm_deadline(&link) })
    }
}

// ---- Internals ----

impl Escrow {
    fn config(env: &Env) -> Config {
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        env.storage().instance().get(&DataKey::Config).unwrap()
    }

    fn load(env: &Env, link_id: u64) -> Result<Link, Error> {
        env.storage()
            .persistent()
            .get(&DataKey::Link(link_id))
            .ok_or(Error::LinkNotFound)
    }

    fn save(env: &Env, link_id: u64, link: &Link) {
        let key = DataKey::Link(link_id);
        env.storage().persistent().set(&key, link);
        env.storage().persistent().extend_ttl(&key, TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    fn expect(link: &Link, status: Status) -> Result<(), Error> {
        if link.status == status {
            Ok(())
        } else {
            Err(Error::InvalidState)
        }
    }

    fn buyer_of(link: &Link) -> Result<Address, Error> {
        link.buyer.clone().ok_or(Error::InvalidState)
    }

    fn ship_deadline(link: &Link) -> u64 {
        link.paid_at + link.ship_window
    }

    fn confirm_deadline(link: &Link) -> u64 {
        link.shipped_at + link.confirm_window
    }

    /// State is written before any token moves (checks, effects, then interactions).
    #[allow(clippy::too_many_arguments)]
    fn set_status(
        env: &Env,
        link_id: u64,
        link: &mut Link,
        status: Status,
        to_seller: i128,
        fee: i128,
        to_buyer: i128,
    ) {
        link.status = status;
        Self::save(env, link_id, link);
        StatusChanged { link_id, status, to_seller, fee, to_buyer }.publish(env);
    }

    fn release(env: &Env, link_id: u64, link: &mut Link) -> Result<(), Error> {
        let fee = link.amount * link.fee_bps as i128 / BPS;
        let to_seller = link.amount - fee;
        Self::set_status(env, link_id, link, Status::Released, to_seller, fee, 0);

        let token = token::TokenClient::new(env, &link.asset);
        let this = env.current_contract_address();
        token.transfer(&this, &link.seller, &to_seller);
        if fee > 0 {
            token.transfer(&this, &Self::config(env).fee_to, &fee);
        }
        Ok(())
    }

    fn refund(env: &Env, link_id: u64, link: &mut Link) -> Result<(), Error> {
        let buyer = Self::buyer_of(link)?;
        let amount = link.amount;
        Self::set_status(env, link_id, link, Status::Refunded, 0, 0, amount);
        token::TokenClient::new(env, &link.asset).transfer(
            &env.current_contract_address(),
            &buyer,
            &amount,
        );
        Ok(())
    }
}

#[cfg(test)]
mod test;
