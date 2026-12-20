extern crate std;

use super::*;
use p256::ecdsa::{signature::hazmat::PrehashSigner, Signature as EcdsaSig, SigningKey};
use sha2::{Digest, Sha256};
use soroban_sdk::{testutils::BytesN as _, vec, Address, Env, IntoVal};
use std::{format, string::String, vec::Vec as StdVec};

struct Passkey {
    key: SigningKey,
}

impl Passkey {
    fn new(seed: u8) -> Self {
        Passkey { key: SigningKey::from_slice(&[seed; 32]).unwrap() }
    }

    fn public_key(&self, env: &Env) -> BytesN<65> {
        let point = self.key.verifying_key().to_encoded_point(false);
        BytesN::from_array(env, point.as_bytes().try_into().unwrap())
    }

    /// Sign the way an authenticator does: over sha256(auth_data || sha256(client_data)).
    fn sign(&self, auth_data: &[u8], client_data: &[u8]) -> [u8; 64] {
        let mut msg = auth_data.to_vec();
        msg.extend_from_slice(&Sha256::digest(client_data));
        let digest = Sha256::digest(&msg);
        let sig: EcdsaSig = self.key.sign_prehash(&digest).unwrap();
        let sig = sig.normalize_s().unwrap_or(sig);
        sig.to_bytes().into()
    }
}

fn b64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut s = String::new();
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        let chars = chunk.len() + 1;
        for k in 0..chars {
            s.push(A[(n >> (18 - 6 * k)) as usize & 63] as char);
        }
    }
    s
}

fn client_data(kind: &str, challenge: &str) -> StdVec<u8> {
    format!(r#"{{"type":"{kind}","challenge":"{challenge}","origin":"https://lockt.app","crossOrigin":false}}"#)
        .into_bytes()
}

fn auth_data(flags: u8) -> StdVec<u8> {
    let mut d = [0x49u8; 32].to_vec(); // rpIdHash
    d.push(flags);
    d.extend_from_slice(&[0, 0, 0, 1]); // sign count
    d
}

struct Setup {
    env: Env,
    account: Address,
    passkey: Passkey,
}

fn setup() -> Setup {
    let env = Env::default();
    let passkey = Passkey::new(7);
    let account = env.register(PasskeyAccount, (passkey.public_key(&env),));
    Setup { env, account, passkey }
}

fn check(s: &Setup, payload: &BytesN<32>, sig: Signature) -> Result<(), Result<Error, soroban_sdk::InvokeError>> {
    s.env.try_invoke_contract_check_auth::<Error>(&s.account, payload, sig.into_val(&s.env), &vec![&s.env])
}

fn signature(s: &Setup, signer: &Passkey, ad: &[u8], cd: &[u8]) -> Signature {
    Signature {
        authenticator_data: Bytes::from_slice(&s.env, ad),
        client_data_json: Bytes::from_slice(&s.env, cd),
        signature: BytesN::from_array(&s.env, &signer.sign(ad, cd)),
    }
}

#[test]
fn base64url_matches_reference() {
    for seed in [0u8, 1, 0x7f, 0xfe, 0xff] {
        let input = [seed; 32];
        let mut varied = input;
        for (i, b) in varied.iter_mut().enumerate() {
            *b = b.wrapping_add((i as u8).wrapping_mul(37));
        }
        for bytes in [input, varied] {
            assert_eq!(&base64url_32(&bytes)[..], b64url(&bytes).as_bytes());
        }
    }
}

#[test]
fn stores_public_key() {
    let s = setup();
    let client = PasskeyAccountClient::new(&s.env, &s.account);
    assert_eq!(client.public_key(), s.passkey.public_key(&s.env));
}

#[test]
fn accepts_a_real_passkey_signature() {
    let s = setup();
    let payload = BytesN::<32>::random(&s.env);
    let cd = client_data("webauthn.get", &b64url(&payload.to_array()));
    let ad = auth_data(0x05); // user present + user verified
    assert_eq!(check(&s, &payload, signature(&s, &s.passkey, &ad, &cd)), Ok(()));
}

#[test]
fn rejects_a_signature_for_a_different_action() {
    let s = setup();
    let signed_for = BytesN::<32>::random(&s.env);
    let replayed_on = BytesN::<32>::random(&s.env);
    let cd = client_data("webauthn.get", &b64url(&signed_for.to_array()));
    let sig = signature(&s, &s.passkey, &auth_data(0x05), &cd);
    assert_eq!(check(&s, &replayed_on, sig), Err(Ok(Error::ChallengeMismatch)));
}

#[test]
fn rejects_a_registration_response() {
    let s = setup();
    let payload = BytesN::<32>::random(&s.env);
    let cd = client_data("webauthn.create", &b64url(&payload.to_array()));
    let sig = signature(&s, &s.passkey, &auth_data(0x05), &cd);
    assert_eq!(check(&s, &payload, sig), Err(Ok(Error::ChallengeMismatch)));
}

#[test]
fn rejects_a_challenge_with_extra_characters() {
    let s = setup();
    let payload = BytesN::<32>::random(&s.env);
    let cd = client_data("webauthn.get", &format!("{}AA", b64url(&payload.to_array())));
    let sig = signature(&s, &s.passkey, &auth_data(0x05), &cd);
    assert_eq!(check(&s, &payload, sig), Err(Ok(Error::ChallengeMismatch)));
}

#[test]
fn rejects_when_user_was_not_present() {
    let s = setup();
    let payload = BytesN::<32>::random(&s.env);
    let cd = client_data("webauthn.get", &b64url(&payload.to_array()));
    let sig = signature(&s, &s.passkey, &auth_data(0x04), &cd);
    assert_eq!(check(&s, &payload, sig), Err(Ok(Error::UserNotPresent)));
}

#[test]
fn rejects_another_persons_passkey() {
    let s = setup();
    let payload = BytesN::<32>::random(&s.env);
    let cd = client_data("webauthn.get", &b64url(&payload.to_array()));
    let sig = signature(&s, &Passkey::new(9), &auth_data(0x05), &cd);
    assert!(check(&s, &payload, sig).is_err());
}

#[test]
fn rejects_tampered_client_data() {
    let s = setup();
    let payload = BytesN::<32>::random(&s.env);
    let cd = client_data("webauthn.get", &b64url(&payload.to_array()));
    let mut sig = signature(&s, &s.passkey, &auth_data(0x05), &cd);
    // Same challenge, different origin: the signature no longer matches.
    let forged = String::from_utf8(cd).unwrap().replace("lockt.app", "evil.app");
    sig.client_data_json = Bytes::from_slice(&s.env, forged.as_bytes());
    assert!(check(&s, &payload, sig).is_err());
}
