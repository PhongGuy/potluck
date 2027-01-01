//! Verifying a fetched release: the minisign signature against the trusted keys, then every
//! manifest field.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use potluck::update::{Release, TrustedKeys, UpdateError, verify_release};
use serde_json::{Value, json};

use crate::common::release::{DIGEST, TestKey, manifest};

fn signed(key: &TestKey, body: &[u8]) -> Result<Release, UpdateError> {
    verify_release(&key.trusted(), body, &key.sign(body))
}

#[test]
fn a_signed_manifest_becomes_a_release() {
    let key = TestKey::new();
    let release = signed(&key, &manifest("1.2.0")).unwrap();
    assert_eq!(release.version(), "1.2.0");
    assert_eq!(release.digest(), DIGEST);
    assert_eq!(release.published(), "2026-11-20T10:00:00Z");
    assert_eq!(
        release.notes_url(),
        "https://github.com/PhongGuy/potluck/releases/tag/v1.2.0"
    );
}

#[test]
fn unknown_fields_are_ignored_and_published_is_normalised_to_utc() {
    let key = TestKey::new();
    let mut doc: Value = serde_json::from_slice(&manifest("1.2.0")).unwrap();
    doc["published"] = json!("2026-11-20T12:30:00+02:00");
    doc["channel"] = json!("stable");
    let release = signed(&key, doc.to_string().as_bytes()).unwrap();
    assert_eq!(release.published(), "2026-11-20T10:30:00Z");
}

#[test]
fn any_listed_key_may_sign() {
    let (a, b) = (TestKey::new(), TestKey::new());
    let keys = TrustedKeys::parse(&format!("{}\n{}\n", a.keys_line(), b.keys_line())).unwrap();
    let body = manifest("1.2.0");
    assert!(verify_release(&keys, &body, &b.sign(&body)).is_ok());
}

#[test]
fn either_key_of_a_list_with_two_algorithms_may_sign() {
    let (pq, ed) = (TestKey::post_quantum(), TestKey::new());
    let body = manifest("1.2.0");
    let signatures = [pq.sign(&body), ed.sign(&body)];
    let stranger = TestKey::new().sign(&body);
    for (first, second) in [(&pq, &ed), (&ed, &pq)] {
        let list = format!("{}\n{}\n", first.keys_line(), second.keys_line());
        let keys = TrustedKeys::parse(&list).unwrap();
        for sig in &signatures {
            let found = verify_release(&keys, &body, sig);
            assert!(found.is_ok(), "{found:?}");
            let changed = verify_release(&keys, &manifest("9.9.9"), sig);
            assert_eq!(changed, Err(UpdateError::BadSignature));
        }
        let unknown = verify_release(&keys, &body, &stranger);
        assert_eq!(unknown, Err(UpdateError::UnknownKey));
    }
}

#[test]
fn a_key_not_in_the_list_is_an_unknown_key() {
    let (trusted, other) = (TestKey::new(), TestKey::new());
    let body = manifest("1.2.0");
    assert_eq!(
        verify_release(&trusted.trusted(), &body, &other.sign(&body)),
        Err(UpdateError::UnknownKey)
    );
}

#[test]
fn changed_bytes_do_not_verify() {
    let key = TestKey::new();
    let sig = key.sign(&manifest("1.2.0"));
    assert_eq!(
        verify_release(&key.trusted(), &manifest("9.9.9"), &sig),
        Err(UpdateError::BadSignature)
    );
}

/// minisign's published test vectors: one key's signatures over `test`, legacy and prehashed.
/// The prehashed one gets as far as the manifest, so the legacy one is refused for its kind.
#[test]
fn a_legacy_signature_is_refused() {
    let key = "untrusted comment: test\n\
        RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3\n";
    let keys = TrustedKeys::parse(&STANDARD.encode(key)).unwrap();
    let legacy = "untrusted comment: signature from minisign secret key\n\
        RWQf6LRCGA9i59SLOFxz6NxvASXDJeRtuZykwQepbDEGt87ig1BNpWaVWuNrm73YiIiJbq71Wi+dP9eKL8OC351vwIasSSbXxwA=\n\
        trusted comment: timestamp:1555779966\tfile:test\n\
        QtKMXWyYcwdpZAlPF7tE2ENJkRd1ujvKjlj1m9RtHTBnZPa5WKU5uWRs5GoP5M/VqE81QFuMKI5k/SfNQUaOAA==\n";
    let prehashed = "untrusted comment: signature from minisign secret key\n\
        RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=\n\
        trusted comment: timestamp:1556193335\tfile:test\n\
        y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==\n";
    let check = |sig: &str| verify_release(&keys, b"test", STANDARD.encode(sig).as_bytes());
    assert_eq!(check(legacy), Err(UpdateError::BadSignature));
    assert_eq!(
        check(prehashed),
        Err(UpdateError::Manifest { field: "json" })
    );
}

#[test]
fn a_sig_file_that_is_not_a_signature_box_is_a_format_error() {
    let key = TestKey::new();
    let body = manifest("1.2.0");
    for sig in [&b"%%% not base64"[..], b"aGVsbG8K\n", b""] {
        assert_eq!(
            verify_release(&key.trusted(), &body, sig),
            Err(UpdateError::SignatureFormat),
            "{sig:?}"
        );
    }
}

#[test]
fn each_malformed_field_is_named_even_when_signed() {
    let key = TestKey::new();
    let upper = format!("sha256:{}", DIGEST["sha256:".len()..].to_uppercase());
    let sha512 = format!("sha512:{}", &DIGEST["sha256:".len()..]);
    let cases: [(&str, Value, &'static str); 9] = [
        ("version", json!("1.2"), "version"),
        ("version", json!(12), "json"),
        ("digest", json!(upper), "digest"),
        ("digest", json!("sha256:abc"), "digest"),
        ("digest", json!(sha512), "digest"),
        ("image", json!("ghcr.io/someone/potluck"), "image"),
        ("published", json!("yesterday"), "published"),
        (
            "notes_url",
            json!("http://github.com/PhongGuy/potluck/releases"),
            "notes_url",
        ),
        ("notes_url", json!("not a url"), "notes_url"),
    ];
    for (name, value, field) in cases {
        let mut doc: Value = serde_json::from_slice(&manifest("1.2.0")).unwrap();
        doc[name] = value.clone();
        assert_eq!(
            signed(&key, doc.to_string().as_bytes()),
            Err(UpdateError::Manifest { field }),
            "{name} = {value}"
        );
    }
    assert_eq!(
        signed(&key, b"not json"),
        Err(UpdateError::Manifest { field: "json" })
    );
    let mut missing: Value = serde_json::from_slice(&manifest("1.2.0")).unwrap();
    missing.as_object_mut().unwrap().remove("digest");
    assert_eq!(
        signed(&key, missing.to_string().as_bytes()),
        Err(UpdateError::Manifest { field: "json" })
    );
}

#[test]
fn verification_does_not_judge_the_version_order() {
    let key = TestKey::new();
    for v in ["0.0.1", "2.0.0-rc.1", "1.2.0+build.5"] {
        assert_eq!(signed(&key, &manifest(v)).unwrap().version(), v);
    }
}
