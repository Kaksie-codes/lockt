#![cfg(test)]
extern crate std;

use super::*;
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token::{StellarAssetClient, TokenClient},
    Address, BytesN, Env,
};

const PRICE: i128 = 150_000_0000000; // 150,000 with 7 decimals, like a Stellar asset
const FEE_BPS: u32 = 150; // 1.5%
const SHIP: u64 = 3 * 24 * 60 * 60;
const CONFIRM: u64 = 3 * 24 * 60 * 60;
const START: u64 = 1_800_000_000;

struct T<'a> {
    env: Env,
    escrow: EscrowClient<'a>,
    escrow_id: Address,
    token: TokenClient<'a>,
    asset: Address,
    admin: Address,
    arbiter: Address,
    fee_to: Address,
    seller: Address,
    buyer: Address,
}

fn setup<'a>() -> T<'a> {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(START);

    let issuer = Address::generate(&env);
    let asset = env.register_stellar_asset_contract_v2(issuer).address();

    let admin = Address::generate(&env);
    let arbiter = Address::generate(&env);
    let fee_to = Address::generate(&env);
    let seller = Address::generate(&env);
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &asset).mint(&buyer, &(PRICE * 3));

    let escrow_id = env.register(Escrow, (admin.clone(), arbiter.clone(), fee_to.clone(), FEE_BPS));
    let escrow = EscrowClient::new(&env, &escrow_id);
    escrow.set_asset(&asset, &true);
    let token = TokenClient::new(&env, &asset);

    T { env, escrow, escrow_id, token, asset, admin, arbiter, fee_to, seller, buyer }
}

impl T<'_> {
    fn item(&self) -> BytesN<32> {
        BytesN::from_array(&self.env, &[7u8; 32])
    }

    fn create(&self) -> u64 {
        self.escrow.create_link(&self.seller, &self.asset, &PRICE, &SHIP, &CONFIRM, &self.item())
    }

    fn paid(&self) -> u64 {
        let id = self.create();
        self.escrow.pay(&id, &self.buyer);
        id
    }

    fn shipped(&self) -> u64 {
        let id = self.paid();
        self.escrow.mark_shipped(&id);
        id
    }

    fn advance(&self, secs: u64) {
        let now = self.env.ledger().timestamp();
        self.env.ledger().set_timestamp(now + secs);
    }

    fn status(&self, id: u64) -> Status {
        self.escrow.get_link(&id).status
    }

    fn bal(&self, who: &Address) -> i128 {
        self.token.balance(who)
    }

    /// The address whose signature the last call required.
    fn last_signer(&self) -> Address {
        let auths = self.env.auths();
        assert!(!auths.is_empty(), "expected the call to require a signature");
        auths[0].0.clone()
    }

    fn fee(&self) -> i128 {
        PRICE * FEE_BPS as i128 / 10_000
    }
}

// ---------- Happy paths ----------

#[test]
fn create_link_stores_terms_and_holds_no_money() {
    let t = setup();
    let id = t.create();
    assert_eq!(id, 0);
    assert_eq!(t.last_signer(), t.seller);

    let link = t.escrow.get_link(&id);
    assert_eq!(link.status, Status::Open);
    assert_eq!(link.amount, PRICE);
    assert_eq!(link.fee_bps, FEE_BPS);
    assert_eq!(link.buyer, None);
    assert_eq!(link.created_at, START);
    assert_eq!(t.escrow.link_count(), 1);
    assert_eq!(t.bal(&t.escrow_id), 0);
}

#[test]
fn pay_locks_the_money_in_the_contract() {
    let t = setup();
    let id = t.create();
    t.escrow.pay(&id, &t.buyer);
    assert_eq!(t.last_signer(), t.buyer);

    let link = t.escrow.get_link(&id);
    assert_eq!(link.status, Status::Paid);
    assert_eq!(link.buyer, Some(t.buyer.clone()));
    assert_eq!(link.paid_at, START);
    assert_eq!(t.bal(&t.escrow_id), PRICE);
    assert_eq!(t.bal(&t.buyer), PRICE * 2);
    assert_eq!(t.escrow.ship_by(&id), START + SHIP);
}

#[test]
fn confirm_pays_the_seller_minus_the_fee() {
    let t = setup();
    let id = t.shipped();
    t.escrow.confirm(&id);
    assert_eq!(t.last_signer(), t.buyer);

    assert_eq!(t.status(id), Status::Released);
    assert_eq!(t.bal(&t.seller), PRICE - t.fee());
    assert_eq!(t.bal(&t.fee_to), t.fee());
    assert_eq!(t.bal(&t.escrow_id), 0);
}

#[test]
fn buyer_can_confirm_before_shipping_for_in_person_handover() {
    let t = setup();
    let id = t.paid();
    t.escrow.confirm(&id);
    assert_eq!(t.status(id), Status::Released);
    assert_eq!(t.bal(&t.seller), PRICE - t.fee());
}

#[test]
fn silent_buyer_means_the_seller_is_paid_after_the_window() {
    let t = setup();
    let id = t.shipped();
    assert_eq!(t.escrow.confirm_by(&id), START + CONFIRM);

    t.advance(CONFIRM - 1);
    assert_eq!(t.escrow.try_release_after_timeout(&id), Err(Ok(Error::ConfirmWindowNotOver)));

    t.advance(1);
    t.escrow.release_after_timeout(&id);
    assert_eq!(t.status(id), Status::Released);
    assert_eq!(t.bal(&t.seller), PRICE - t.fee());
}

#[test]
fn release_after_timeout_needs_no_signature() {
    let t = setup();
    let id = t.shipped();
    t.advance(CONFIRM);
    t.escrow.release_after_timeout(&id);
    assert!(t.env.auths().is_empty());
}

#[test]
fn seller_who_never_ships_means_the_buyer_is_refunded() {
    let t = setup();
    let id = t.paid();

    t.advance(SHIP);
    assert_eq!(t.escrow.try_refund_unshipped(&id), Err(Ok(Error::ShipDeadlineNotPassed)));

    t.advance(1);
    t.escrow.refund_unshipped(&id);
    assert!(t.env.auths().is_empty());
    assert_eq!(t.status(id), Status::Refunded);
    assert_eq!(t.bal(&t.buyer), PRICE * 3);
    assert_eq!(t.bal(&t.fee_to), 0);
}

#[test]
fn dispute_then_arbiter_pays_the_seller() {
    let t = setup();
    let id = t.shipped();
    t.escrow.dispute(&id);
    assert_eq!(t.last_signer(), t.buyer);
    assert_eq!(t.status(id), Status::Disputed);

    t.escrow.resolve(&id, &true);
    assert_eq!(t.last_signer(), t.arbiter);
    assert_eq!(t.status(id), Status::Released);
    assert_eq!(t.bal(&t.seller), PRICE - t.fee());
}

#[test]
fn dispute_then_arbiter_refunds_the_buyer_in_full() {
    let t = setup();
    let id = t.shipped();
    t.escrow.dispute(&id);
    t.escrow.resolve(&id, &false);
    assert_eq!(t.status(id), Status::Refunded);
    assert_eq!(t.bal(&t.buyer), PRICE * 3);
    assert_eq!(t.bal(&t.seller), 0);
    assert_eq!(t.bal(&t.fee_to), 0);
}

#[test]
fn seller_cancels_an_unpaid_link() {
    let t = setup();
    let id = t.create();
    t.escrow.cancel(&id);
    assert_eq!(t.last_signer(), t.seller);
    assert_eq!(t.status(id), Status::Cancelled);
    assert_eq!(t.escrow.try_pay(&id, &t.buyer), Err(Ok(Error::InvalidState)));
}

#[test]
fn seller_cancels_after_payment_and_buyer_gets_everything_back() {
    let t = setup();
    let id = t.paid();
    t.escrow.cancel(&id);
    assert_eq!(t.status(id), Status::Refunded);
    assert_eq!(t.bal(&t.buyer), PRICE * 3);
}

// ---------- Timing rules ----------

#[test]
fn seller_can_ship_right_up_to_the_deadline_but_not_after() {
    let t = setup();
    let on_time = t.paid();
    let late = t.paid();
    t.advance(SHIP);
    t.escrow.mark_shipped(&on_time);
    t.advance(1);
    assert_eq!(t.escrow.try_mark_shipped(&late), Err(Ok(Error::ShipDeadlinePassed)));
}

#[test]
fn dispute_is_closed_once_the_confirm_window_ends() {
    let t = setup();
    let id = t.shipped();
    t.advance(CONFIRM - 1);
    let ok = t.shipped();
    t.escrow.dispute(&ok);

    t.advance(1);
    assert_eq!(t.escrow.try_dispute(&id), Err(Ok(Error::ConfirmWindowOver)));
}

#[test]
fn a_disputed_link_cannot_be_released_by_timeout() {
    let t = setup();
    let id = t.shipped();
    t.escrow.dispute(&id);
    t.advance(CONFIRM * 10);
    assert_eq!(t.escrow.try_release_after_timeout(&id), Err(Ok(Error::InvalidState)));
    assert_eq!(t.bal(&t.escrow_id), PRICE);
}

#[test]
fn a_shipped_link_cannot_be_refunded_as_unshipped() {
    let t = setup();
    let id = t.shipped();
    t.advance(SHIP * 10);
    assert_eq!(t.escrow.try_refund_unshipped(&id), Err(Ok(Error::InvalidState)));
}

// ---------- Wrong state ----------

#[test]
fn a_link_can_only_be_paid_once() {
    let t = setup();
    let id = t.paid();
    let other = Address::generate(&t.env);
    StellarAssetClient::new(&t.env, &t.asset).mint(&other, &PRICE);
    assert_eq!(t.escrow.try_pay(&id, &other), Err(Ok(Error::InvalidState)));
}

#[test]
fn settled_links_stay_settled() {
    let t = setup();
    let id = t.shipped();
    t.escrow.confirm(&id);
    assert_eq!(t.escrow.try_confirm(&id), Err(Ok(Error::InvalidState)));
    assert_eq!(t.escrow.try_dispute(&id), Err(Ok(Error::InvalidState)));
    assert_eq!(t.escrow.try_cancel(&id), Err(Ok(Error::InvalidState)));
    assert_eq!(t.escrow.try_resolve(&id, &false), Err(Ok(Error::InvalidState)));
    assert_eq!(t.escrow.try_release_after_timeout(&id), Err(Ok(Error::InvalidState)));
}

#[test]
fn nothing_to_confirm_or_dispute_before_payment() {
    let t = setup();
    let id = t.create();
    assert_eq!(t.escrow.try_confirm(&id), Err(Ok(Error::InvalidState)));
    assert_eq!(t.escrow.try_dispute(&id), Err(Ok(Error::InvalidState)));
    assert_eq!(t.escrow.try_mark_shipped(&id), Err(Ok(Error::InvalidState)));
}

#[test]
fn seller_cannot_cancel_after_shipping() {
    let t = setup();
    let id = t.shipped();
    assert_eq!(t.escrow.try_cancel(&id), Err(Ok(Error::InvalidState)));
}

#[test]
fn arbiter_can_only_act_on_disputes() {
    let t = setup();
    let id = t.shipped();
    assert_eq!(t.escrow.try_resolve(&id, &true), Err(Ok(Error::InvalidState)));
}

#[test]
fn unknown_link() {
    let t = setup();
    assert_eq!(t.escrow.try_get_link(&99), Err(Ok(Error::LinkNotFound)));
    assert_eq!(t.escrow.try_pay(&99, &t.buyer), Err(Ok(Error::LinkNotFound)));
}

// ---------- Who can take part ----------

#[test]
fn seller_cannot_pay_their_own_link() {
    let t = setup();
    let id = t.create();
    assert_eq!(t.escrow.try_pay(&id, &t.seller), Err(Ok(Error::SellerCannotPay)));
}

#[test]
fn arbiter_cannot_buy_or_sell() {
    let t = setup();
    let id = t.create();
    assert_eq!(t.escrow.try_pay(&id, &t.arbiter), Err(Ok(Error::ArbiterCannotTrade)));
    assert_eq!(
        t.escrow.try_create_link(&t.arbiter, &t.asset, &PRICE, &SHIP, &CONFIRM, &t.item()),
        Err(Ok(Error::ArbiterCannotTrade))
    );
}

#[test]
fn each_action_needs_the_right_signer() {
    let t = setup();
    let id = t.paid();
    t.escrow.mark_shipped(&id);
    assert_eq!(t.last_signer(), t.seller);
    t.escrow.dispute(&id);
    assert_eq!(t.last_signer(), t.buyer);
    t.escrow.resolve(&id, &true);
    assert_eq!(t.last_signer(), t.arbiter);
    t.escrow.set_asset(&t.asset, &true);
    assert_eq!(t.last_signer(), t.admin);
}

#[test]
#[should_panic]
fn a_stranger_cannot_mark_shipped() {
    let t = setup();
    let id = t.paid();
    // Turn off blanket auth: nobody has signed, so the seller's signature is missing.
    t.env.set_auths(&[]);
    t.escrow.mark_shipped(&id);
}

#[test]
#[should_panic]
fn a_stranger_cannot_resolve_a_dispute() {
    let t = setup();
    let id = t.shipped();
    t.escrow.dispute(&id);
    t.env.set_auths(&[]);
    t.escrow.resolve(&id, &true);
}

// ---------- Inputs ----------

#[test]
fn rejects_bad_amounts_and_windows() {
    let t = setup();
    let item = t.item();
    let s = &t.seller;
    let a = &t.asset;
    assert_eq!(t.escrow.try_create_link(s, a, &0, &SHIP, &CONFIRM, &item), Err(Ok(Error::InvalidAmount)));
    assert_eq!(t.escrow.try_create_link(s, a, &-5, &SHIP, &CONFIRM, &item), Err(Ok(Error::InvalidAmount)));
    assert_eq!(t.escrow.try_create_link(s, a, &PRICE, &59, &CONFIRM, &item), Err(Ok(Error::InvalidWindow)));
    assert_eq!(
        t.escrow.try_create_link(s, a, &PRICE, &(MAX_SHIP_WINDOW_SECS + 1), &CONFIRM, &item),
        Err(Ok(Error::InvalidWindow))
    );
    assert_eq!(t.escrow.try_create_link(s, a, &PRICE, &SHIP, &59, &item), Err(Ok(Error::InvalidWindow)));
    assert_eq!(
        t.escrow.try_create_link(s, a, &PRICE, &SHIP, &(MAX_CONFIRM_WINDOW_SECS + 1), &item),
        Err(Ok(Error::InvalidWindow))
    );
}

#[test]
fn only_allowed_assets_can_be_used() {
    let t = setup();
    let other = t.env.register_stellar_asset_contract_v2(Address::generate(&t.env)).address();
    assert_eq!(
        t.escrow.try_create_link(&t.seller, &other, &PRICE, &SHIP, &CONFIRM, &t.item()),
        Err(Ok(Error::AssetNotAllowed))
    );
    assert!(!t.escrow.is_asset_allowed(&other));
}

#[test]
fn blocking_an_asset_never_traps_money_already_paid() {
    let t = setup();
    let id = t.shipped();
    t.escrow.set_asset(&t.asset, &false);
    assert!(!t.escrow.is_asset_allowed(&t.asset));
    t.escrow.confirm(&id);
    assert_eq!(t.bal(&t.seller), PRICE - t.fee());
}

// ---------- Fees and config ----------

#[test]
fn the_fee_is_fixed_when_the_link_is_created() {
    let t = setup();
    let id = t.shipped();
    t.escrow.set_config(&t.arbiter, &t.fee_to, &500);
    t.escrow.confirm(&id);
    assert_eq!(t.bal(&t.fee_to), t.fee()); // still 1.5%, not 5%
}

#[test]
fn zero_fee_pays_the_seller_everything() {
    let t = setup();
    t.escrow.set_config(&t.arbiter, &t.fee_to, &0);
    let id = t.shipped();
    t.escrow.confirm(&id);
    assert_eq!(t.bal(&t.seller), PRICE);
    assert_eq!(t.bal(&t.fee_to), 0);
}

#[test]
fn fee_can_never_exceed_five_percent() {
    let t = setup();
    assert_eq!(
        t.escrow.try_set_config(&t.arbiter, &t.fee_to, &(MAX_FEE_BPS + 1)),
        Err(Ok(Error::InvalidFee))
    );
}

#[test]
#[should_panic(expected = "fee too high")]
fn constructor_rejects_a_high_fee() {
    let env = Env::default();
    let a = Address::generate(&env);
    env.register(Escrow, (a.clone(), a.clone(), a, MAX_FEE_BPS + 1));
}

#[test]
fn admin_can_hand_over_admin() {
    let t = setup();
    let next = Address::generate(&t.env);
    t.escrow.set_admin(&next);
    assert_eq!(t.escrow.get_config().admin, next);
    t.escrow.set_asset(&t.asset, &true);
    assert_eq!(t.last_signer(), next);
}

#[test]
fn many_links_stay_independent() {
    let t = setup();
    let a = t.shipped();
    let b = t.paid();
    t.escrow.confirm(&a);
    t.escrow.cancel(&b);
    assert_eq!(t.status(a), Status::Released);
    assert_eq!(t.status(b), Status::Refunded);
    assert_eq!(t.escrow.link_count(), 2);
    assert_eq!(t.bal(&t.escrow_id), 0);
}
