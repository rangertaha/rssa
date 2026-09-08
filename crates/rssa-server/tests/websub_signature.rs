//! The HMAC check on a WebSub delivery.
//!
//! These routes are the only ones an anonymous caller can reach, so the
//! signature check is worth pinning directly rather than through a live hub.
//!
//! Note what this is and is not. Because a delivery's body is discarded and the
//! delivery only triggers a fetch of a feed rssa already polls, a signature
//! failure is a rate-limit and a diagnostic rather than a wall holding back
//! injected articles. That is deliberate — the system stays safe even if this
//! check is wrong — but "safe when wrong" is not a reason to leave it wrong.

use rssa_server::api::websub::signature_matches;

const SECRET: &[u8] = b"a shared secret, 32 bytes or so.";
const BODY: &[u8] = b"<feed><entry><title>A story</title></entry></feed>";

/// The signature a correct hub would send.
fn sign(secret: &[u8], body: &[u8]) -> String {
    use hmac::{Mac, SimpleHmac};
    use sha2::Sha256;
    let mut mac = SimpleHmac::<Sha256>::new_from_slice(secret).expect("any key length");
    mac.update(body);
    format!(
        "sha256={}",
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

#[test]
fn a_correctly_signed_delivery_verifies() {
    assert!(signature_matches(&sign(SECRET, BODY), SECRET, BODY));
}

#[test]
fn a_body_changed_in_flight_does_not_verify() {
    let signature = sign(SECRET, BODY);
    let tampered = b"<feed><entry><title>Not that story</title></entry></feed>";
    assert!(
        !signature_matches(&signature, SECRET, tampered),
        "the signature covers the body; changing it must invalidate the signature"
    );
}

#[test]
fn the_wrong_secret_does_not_verify() {
    let signature = sign(b"someone else's secret, also long", BODY);
    assert!(!signature_matches(&signature, SECRET, BODY));
}

#[test]
fn a_missing_or_malformed_header_does_not_verify() {
    for header in ["", "sha256", "=abcd", "sha256=", "garbage"] {
        assert!(
            !signature_matches(header, SECRET, BODY),
            "`{header}` must not verify"
        );
    }
}

#[test]
fn odd_length_hex_does_not_verify() {
    // A truncated digest is the shape a naive prefix comparison would accept.
    assert!(!signature_matches("sha256=abc", SECRET, BODY));
}

#[test]
fn sha1_is_refused_even_when_it_would_be_correct() {
    // The specification permits SHA-1 and rssa does not carry it. The only cost
    // is that a hub stuck on SHA-1 has its deliveries rejected — and a delivery
    // is a hint, not data.
    let signature = sign(SECRET, BODY).replace("sha256=", "sha1=");
    assert!(!signature_matches(&signature, SECRET, BODY));
}

#[test]
fn the_method_name_is_matched_case_insensitively() {
    let signature = sign(SECRET, BODY).replace("sha256=", "SHA256=");
    assert!(
        signature_matches(&signature, SECRET, BODY),
        "hubs differ on casing and the specification does not require one"
    );
}

#[test]
fn a_signature_for_an_empty_body_still_has_to_be_right() {
    // A hub may deliver an empty body as a bare ping. That is fine, and it still
    // has to be signed — otherwise "send nothing" is a way to skip the check.
    assert!(signature_matches(&sign(SECRET, b""), SECRET, b""));
    assert!(!signature_matches("sha256=", SECRET, b""));
}
