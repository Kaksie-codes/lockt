//! Lockt passkey account.
//!
//! A Soroban smart account controlled by one WebAuthn passkey (a P-256 key that lives in
//! the user's phone or laptop). There is no seed phrase and no Stellar secret key: the
//! user approves each action with Face ID, a fingerprint or a device PIN.
//!
//! How a payment is authorized:
//! 1. The app asks the network which authorization the escrow call needs and gets a
//!    32-byte `signature_payload` (a hash of exactly what is being approved).
//! 2. The browser runs a WebAuthn `get()` with that payload as the challenge. The
//!    authenticator signs `sha256(authenticator_data || sha256(client_data_json))`.
//! 3. The network calls `__check_auth` here, and this contract checks that:
//!    - the challenge inside `client_data_json` is that payload (so the signature can't
//!      be replayed for a different action),
//!    - the user was present (the UP flag in `authenticator_data`),
//!    - the P-256 signature is valid for the stored public key.
//!
//! Fees are not paid by this account. Lockt's sponsor account is the transaction source
//! and pays them, so a new user can act without holding any XLM.

#![no_std]

use soroban_sdk::{
    auth::{Context, CustomAccountInterface},
    contract, contracterror, contractimpl, contracttype,
    crypto::Hash,
    symbol_short, Bytes, BytesN, Env, Symbol, Vec,
};

const PUBKEY: Symbol = symbol_short!("pk");

/// Ledgers close roughly every 5 seconds.
const DAY_IN_LEDGERS: u32 = 17_280;
const TTL_EXTEND_TO: u32 = 90 * DAY_IN_LEDGERS;
const TTL_THRESHOLD: u32 = TTL_EXTEND_TO - DAY_IN_LEDGERS;

/// The bytes before the challenge value in `client_data_json`. Browsers always write the
/// keys in this order with no spaces (WebAuthn Level 2, section 5.8.1.1).
const TYPE_AND_CHALLENGE: &[u8] = b"{\"type\":\"webauthn.get\",\"challenge\":\"";

/// Bit 0 of the flags byte in `authenticator_data`: the user was present.
const FLAG_USER_PRESENT: u8 = 0x01;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// `client_data_json` isn't a `webauthn.get` response with the expected challenge.
    ChallengeMismatch = 1,
    /// `authenticator_data` is too short or the user-present flag isn't set.
    UserNotPresent = 2,
}

/// What the browser hands back from `navigator.credentials.get()`, with the DER
/// signature converted to the 64-byte `r || s` form (low-S) the host expects.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Signature {
    pub authenticator_data: Bytes,
    pub client_data_json: Bytes,
    pub signature: BytesN<64>,
}

#[contract]
pub struct PasskeyAccount;

#[contractimpl]
impl PasskeyAccount {
    /// `public_key` is the passkey's uncompressed P-256 key: 0x04 || x || y.
    pub fn __constructor(env: Env, public_key: BytesN<65>) {
        env.storage().instance().set(&PUBKEY, &public_key);
        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
    }

    pub fn public_key(env: Env) -> BytesN<65> {
        env.storage().instance().get(&PUBKEY).unwrap()
    }
}

#[contractimpl]
impl CustomAccountInterface for PasskeyAccount {
    type Signature = Signature;
    type Error = Error;

    #[allow(non_snake_case)]
    fn __check_auth(
        env: Env,
        signature_payload: Hash<32>,
        signature: Signature,
        _auth_contexts: Vec<Context>,
    ) -> Result<(), Error> {
        // 1. The passkey signed this exact payload, not some other action.
        let expected = base64url_32(&signature_payload.to_array());
        let cdj = &signature.client_data_json;
        let prefix_len = TYPE_AND_CHALLENGE.len() as u32;
        let challenge_end = prefix_len + expected.len() as u32;
        if cdj.len() < challenge_end + 1
            || cdj.slice(0..prefix_len) != Bytes::from_slice(&env, TYPE_AND_CHALLENGE)
            || cdj.slice(prefix_len..challenge_end) != Bytes::from_slice(&env, &expected)
            || cdj.get_unchecked(challenge_end) != b'"'
        {
            return Err(Error::ChallengeMismatch);
        }

        // 2. A person was there to approve it (authenticator_data: rpIdHash[32] || flags || ...).
        let auth = &signature.authenticator_data;
        if auth.len() < 37 || auth.get_unchecked(32) & FLAG_USER_PRESENT == 0 {
            return Err(Error::UserNotPresent);
        }

        // 3. The signature is valid for our key. The host traps on an invalid one.
        let mut signed = auth.clone();
        signed.append(&env.crypto().sha256(cdj).into());
        let digest = env.crypto().sha256(&signed);
        let public_key: BytesN<65> = env.storage().instance().get(&PUBKEY).unwrap();
        env.crypto().secp256r1_verify(&public_key, &digest, &signature.signature);

        env.storage().instance().extend_ttl(TTL_THRESHOLD, TTL_EXTEND_TO);
        Ok(())
    }
}

/// Unpadded base64url of 32 bytes, the form WebAuthn puts the challenge in (43 chars).
fn base64url_32(input: &[u8; 32]) -> [u8; 43] {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = [0u8; 43];
    let mut o = 0;
    let mut i = 0;
    // The first 30 bytes are ten 3-byte groups, each becoming 4 characters.
    while i < 30 {
        let n = (input[i] as u32) << 16 | (input[i + 1] as u32) << 8 | input[i + 2] as u32;
        out[o] = ALPHABET[(n >> 18) as usize & 63];
        out[o + 1] = ALPHABET[(n >> 12) as usize & 63];
        out[o + 2] = ALPHABET[(n >> 6) as usize & 63];
        out[o + 3] = ALPHABET[n as usize & 63];
        o += 4;
        i += 3;
    }
    // The last 2 bytes become 3 characters.
    let n = (input[30] as u32) << 16 | (input[31] as u32) << 8;
    out[40] = ALPHABET[(n >> 18) as usize & 63];
    out[41] = ALPHABET[(n >> 12) as usize & 63];
    out[42] = ALPHABET[(n >> 6) as usize & 63];
    out
}

#[cfg(test)]
mod test;
