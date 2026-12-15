//! `Provider` against the mock IdP: discovery, the authorization URL, the exchange and every ID
//! token the verifier must refuse.

use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use potluck::oidc::{IdpHttp, Provider, ProviderError};
use sha2::{Digest, Sha256};

use crate::common::idp::{CLIENT_ID, CLIENT_SECRET, Fault, Identity, MockIdp};

const REDIRECT: &str = "http://127.0.0.1:8080/api/v1/oidc/callback";
const VERIFIER: &str = "server-pkce-verifier-0123456789abcdefghijklmnopq";

// The production limits: an unoptimised test build signs RSA slowly, so nothing tight here.
fn http() -> IdpHttp {
    IdpHttp::new(false).unwrap()
}

// A 1 s total timeout, only for the test that makes the IdP hang.
fn impatient_http() -> IdpHttp {
    IdpHttp::with_limits(
        false,
        Duration::from_secs(1),
        Duration::from_secs(1),
        1024 * 1024,
    )
    .unwrap()
}

async fn setup() -> (tempfile::TempDir, MockIdp, Provider) {
    let dir = tempfile::tempdir().unwrap();
    let idp = MockIdp::start().await;
    let provider = Provider::new(idp.settings(dir.path(), false), http());
    (dir, idp, provider)
}

async fn sign_in(
    idp: &MockIdp,
    provider: &Provider,
    now: Instant,
) -> Result<potluck::oidc::IdClaims, ProviderError> {
    let url = provider
        .authorize_url_at(now, REDIRECT, "server-state", "server-nonce", VERIFIER)
        .await?;
    let (code, state) = idp.authorize(&url).await;
    assert_eq!(state, "server-state");
    provider
        .sign_in_at(now, REDIRECT, &code, VERIFIER, "server-nonce")
        .await
}

#[tokio::test]
async fn the_authorization_url_carries_the_flow_parameters() {
    let (_dir, idp, provider) = setup().await;
    let url = provider
        .authorize_url_at(
            Instant::now(),
            REDIRECT,
            "server-state",
            "server-nonce",
            VERIFIER,
        )
        .await
        .unwrap();
    assert!(
        url.starts_with(&format!("{}/authorize?", idp.issuer())),
        "{url}"
    );
    let url = url::Url::parse(&url).unwrap();
    let get = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    assert_eq!(get("response_type").as_deref(), Some("code"));
    assert_eq!(get("client_id").as_deref(), Some(CLIENT_ID));
    assert_eq!(get("redirect_uri").as_deref(), Some(REDIRECT));
    assert_eq!(get("state").as_deref(), Some("server-state"));
    assert_eq!(get("nonce").as_deref(), Some("server-nonce"));
    assert_eq!(get("code_challenge_method").as_deref(), Some("S256"));
    assert_eq!(get("prompt").as_deref(), Some("login"));
    assert_eq!(
        get("code_challenge"),
        Some(URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER.as_bytes())))
    );
    let scopes = get("scope").unwrap();
    for scope in ["openid", "email", "profile"] {
        assert!(scopes.split(' ').any(|s| s == scope), "{scopes}");
    }
    assert!(!url.as_str().contains(CLIENT_SECRET));
}

#[tokio::test]
async fn a_good_sign_in_returns_the_claims() {
    let (_dir, idp, provider) = setup().await;
    idp.set_identity(Identity {
        subject: "abc-123".into(),
        email: Some("ada@example.com".into()),
        preferred_username: Some("ada".into()),
        name: Some("Ada L".into()),
    });
    let claims = sign_in(&idp, &provider, Instant::now()).await.unwrap();
    assert_eq!(claims.subject(), "abc-123");
    assert_eq!(claims.email(), Some("ada@example.com"));
    assert_eq!(claims.preferred_username(), Some("ada"));
    assert_eq!(claims.name(), Some("Ada L"));
    assert_eq!(idp.discovery_calls(), 1, "discovery is cached");
}

#[tokio::test]
async fn every_bad_id_token_is_refused() {
    for fault in [
        Fault::WrongIssuer,
        Fault::WrongAudience,
        Fault::Expired,
        Fault::WrongNonce,
        Fault::AlgNone,
    ] {
        let (_dir, idp, provider) = setup().await;
        let url = provider
            .authorize_url_at(Instant::now(), REDIRECT, "s", "server-nonce", VERIFIER)
            .await
            .unwrap();
        let (code, _) = idp.authorize(&url).await;
        idp.set_fault(fault);
        let err = provider
            .sign_in_at(Instant::now(), REDIRECT, &code, VERIFIER, "server-nonce")
            .await
            .unwrap_err();
        assert_eq!(err, ProviderError::Refused, "{fault:?}");
    }
}

// The verifier must keep to RS256 even when discovery advertises HS256, or a token MACed with
// the client secret would pass.
#[tokio::test]
async fn an_hs256_token_is_refused_even_when_the_provider_advertises_it() {
    let (_dir, idp, provider) = setup().await;
    idp.set_fault(Fault::Hs256);
    let err = sign_in(&idp, &provider, Instant::now()).await.unwrap_err();
    assert_eq!(err, ProviderError::Refused);
}

// Fresh keys cannot make a wrong algorithm right, so it must not spend the forced refresh.
#[tokio::test]
async fn a_token_in_a_disallowed_algorithm_forces_no_key_refresh() {
    let (_dir, idp, provider) = setup().await;
    let now = Instant::now();
    sign_in(&idp, &provider, now).await.unwrap();
    let (discovery, jwks) = (idp.discovery_calls(), idp.jwks_calls());
    idp.set_fault(Fault::Hs256);
    let err = sign_in(&idp, &provider, now).await.unwrap_err();
    assert_eq!(err, ProviderError::Refused);
    assert_eq!((idp.discovery_calls(), idp.jwks_calls()), (discovery, jwks));
}

// The pause counts from when the fetch failed: a provider that hangs until the timeout must
// not find the pause already spent.
#[tokio::test]
async fn the_pause_after_a_slow_failure_counts_from_the_failure() {
    let dir = tempfile::tempdir().unwrap();
    let idp = MockIdp::start().await;
    let provider = Provider::new(idp.settings(dir.path(), false), impatient_http());
    idp.set_fault(Fault::Hang);
    let t0 = Instant::now();
    provider
        .authorize_url_at(t0, REDIRECT, "s", "n", VERIFIER)
        .await
        .unwrap_err();
    let waited = t0.elapsed();
    assert!(waited >= Duration::from_millis(900), "the fetch hung");
    idp.set_fault(Fault::None);
    let calls = idp.discovery_calls();
    // Ten seconds after the call began, but less than ten after it failed.
    let err = provider
        .authorize_url_at(
            t0 + Duration::from_millis(10_300),
            REDIRECT,
            "s",
            "n",
            VERIFIER,
        )
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::Unavailable);
    assert_eq!(idp.discovery_calls(), calls, "nothing is fetched yet");
}

#[tokio::test]
async fn a_pkce_verifier_outside_the_rfc_length_is_refused() {
    let (_dir, _idp, provider) = setup().await;
    for verifier in ["short".to_owned(), "v".repeat(129)] {
        let err = provider
            .authorize_url_at(Instant::now(), REDIRECT, "s", "n", &verifier)
            .await
            .unwrap_err();
        assert_eq!(err, ProviderError::Refused, "{} characters", verifier.len());
    }
}

#[tokio::test]
async fn a_failed_exchange_is_refused() {
    let (_dir, idp, provider) = setup().await;
    let now = Instant::now();
    provider
        .authorize_url_at(now, REDIRECT, "s", "n", VERIFIER)
        .await
        .unwrap();
    let err = provider
        .sign_in_at(now, REDIRECT, "never-issued", VERIFIER, "n")
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::Refused);
    let url = provider
        .authorize_url_at(now, REDIRECT, "s", "n", VERIFIER)
        .await
        .unwrap();
    let (code, _) = idp.authorize(&url).await;
    let err = provider
        .sign_in_at(
            now,
            REDIRECT,
            &code,
            "another-verifier-0123456789abcdefghijk",
            "n",
        )
        .await
        .unwrap_err();
    assert_eq!(err, ProviderError::Refused, "wrong PKCE verifier");
}

#[tokio::test]
async fn an_unreachable_provider_is_unavailable_at_the_url_step() {
    for fault in [
        Fault::Unavailable,
        Fault::Redirect,
        Fault::Oversized,
        Fault::Hang,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let idp = MockIdp::start().await;
        let provider = Provider::new(idp.settings(dir.path(), false), impatient_http());
        idp.set_fault(fault);
        let started = Instant::now();
        let err = provider
            .authorize_url_at(Instant::now(), REDIRECT, "s", "n", VERIFIER)
            .await
            .unwrap_err();
        assert_eq!(err, ProviderError::Unavailable, "{fault:?}");
        assert!(started.elapsed() < Duration::from_secs(5), "{fault:?}");
    }
}

#[tokio::test]
async fn a_token_endpoint_outage_is_refused() {
    let (_dir, idp, provider) = setup().await;
    let now = Instant::now();
    let url = provider
        .authorize_url_at(now, REDIRECT, "s", "n", VERIFIER)
        .await
        .unwrap();
    let (code, _) = idp.authorize(&url).await;
    idp.set_fault(Fault::Unavailable);
    assert_eq!(
        provider
            .sign_in_at(now, REDIRECT, &code, VERIFIER, "n")
            .await
            .unwrap_err(),
        ProviderError::Refused
    );
}

#[tokio::test]
async fn an_issuer_differing_by_a_trailing_slash_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let idp = MockIdp::start().await;
    let file = dir.path().join("secret");
    std::fs::write(&file, CLIENT_SECRET).unwrap();
    let issuer = format!("{}/", idp.issuer());
    let settings = potluck::oidc::OidcSettings::from_flags(
        Some(&issuer),
        Some(CLIENT_ID),
        Some(&file),
        None,
        false,
        false,
    )
    .unwrap()
    .unwrap();
    let provider = Provider::new(settings, http());
    assert_eq!(
        provider
            .authorize_url_at(Instant::now(), REDIRECT, "s", "n", VERIFIER)
            .await
            .unwrap_err(),
        ProviderError::Unavailable
    );
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

#[tokio::test]
async fn discovery_is_refreshed_after_a_day_and_kept_when_that_fails() {
    let (_dir, idp, provider) = setup().await;
    let t0 = Instant::now();
    provider
        .authorize_url_at(t0, REDIRECT, "s", "n", VERIFIER)
        .await
        .unwrap();
    provider
        .authorize_url_at(
            t0 + DAY - Duration::from_secs(1),
            REDIRECT,
            "s",
            "n",
            VERIFIER,
        )
        .await
        .unwrap();
    assert_eq!(idp.discovery_calls(), 1);
    provider
        .authorize_url_at(
            t0 + DAY + Duration::from_secs(1),
            REDIRECT,
            "s",
            "n",
            VERIFIER,
        )
        .await
        .unwrap();
    assert_eq!(idp.discovery_calls(), 2);
    idp.set_fault(Fault::Unavailable);
    let late = t0 + 3 * DAY;
    assert!(
        provider
            .authorize_url_at(late, REDIRECT, "s", "n", VERIFIER)
            .await
            .is_ok(),
        "stale cache serves"
    );
    assert_eq!(idp.discovery_calls(), 3);
    provider
        .authorize_url_at(late + Duration::from_secs(5), REDIRECT, "s", "n", VERIFIER)
        .await
        .unwrap();
    assert_eq!(
        idp.discovery_calls(),
        3,
        "no retry within 10 s of a failure"
    );
    idp.set_fault(Fault::None);
    provider
        .authorize_url_at(late + Duration::from_secs(11), REDIRECT, "s", "n", VERIFIER)
        .await
        .unwrap();
    assert_eq!(
        idp.discovery_calls(),
        4,
        "the stale copy is refreshed once the pause is over"
    );
}

#[tokio::test]
async fn a_rotated_key_is_fetched_once_and_the_token_verified_again() {
    let (_dir, idp, provider) = setup().await;
    let t0 = Instant::now();
    sign_in(&idp, &provider, t0).await.unwrap();
    let jwks_before = idp.jwks_calls();
    let discovery_before = idp.discovery_calls();
    let tokens_before = idp.token_calls();
    idp.rotate_key();
    sign_in(&idp, &provider, t0 + Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(idp.jwks_calls(), jwks_before + 1, "one refresh");
    assert_eq!(
        idp.discovery_calls(),
        discovery_before + 1,
        "a refresh is a rediscovery"
    );
    assert_eq!(
        idp.token_calls(),
        tokens_before + 1,
        "the code is exchanged once"
    );
}

#[tokio::test]
async fn two_sign_ins_across_one_rotation_share_a_single_refresh() {
    let (_dir, idp, provider) = setup().await;
    let t0 = Instant::now();
    sign_in(&idp, &provider, t0).await.unwrap();
    let jwks_before = idp.jwks_calls();
    idp.rotate_key();
    let t1 = t0 + Duration::from_secs(1);
    let mut codes = Vec::new();
    for _ in 0..2 {
        let url = provider
            .authorize_url_at(t1, REDIRECT, "server-state", "server-nonce", VERIFIER)
            .await
            .unwrap();
        codes.push(idp.authorize(&url).await.0);
    }
    // On the single-threaded test runtime both sign-ins read the cached keys before either
    // exchange can answer, so the second to reach the forced refresh finds the first's newer
    // copy; without that shortcut the 60 s spacing would refuse it.
    let (a, b) = tokio::join!(
        provider.sign_in_at(t1, REDIRECT, &codes[0], VERIFIER, "server-nonce"),
        provider.sign_in_at(t1, REDIRECT, &codes[1], VERIFIER, "server-nonce"),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(idp.jwks_calls(), jwks_before + 1, "one refresh for both");
}

// The daily refresh lands while a sign-in's code exchange is in flight and fetches the keys
// just before the IdP rotates, so the newer cached copy still lacks the key the token is
// signed with; the sign-in must fetch once more rather than settle for that copy.
#[tokio::test]
async fn a_rotation_after_a_daily_refresh_that_raced_a_sign_in_still_verifies() {
    let (_dir, idp, provider) = setup().await;
    let t0 = Instant::now();
    sign_in(&idp, &provider, t0).await.unwrap();
    let jwks_before = idp.jwks_calls();
    let tokens_before = idp.token_calls();
    let t1 = t0 + Duration::from_secs(1);
    let url = provider
        .authorize_url_at(t1, REDIRECT, "server-state", "server-nonce", VERIFIER)
        .await
        .unwrap();
    let (code, _) = idp.authorize(&url).await;
    let release = idp.hold_token();
    let race = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            while idp.token_calls() == tokens_before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the code exchange reaches the IdP");
        provider
            .authorize_url_at(
                t0 + DAY + Duration::from_secs(3600),
                REDIRECT,
                "s",
                "n",
                VERIFIER,
            )
            .await
            .unwrap();
        assert_eq!(idp.jwks_calls(), jwks_before + 1, "the daily refresh ran");
        idp.rotate_key();
        release.send(()).unwrap();
    };
    let (signed_in, ()) = tokio::join!(
        provider.sign_in_at(t1, REDIRECT, &code, VERIFIER, "server-nonce"),
        race,
    );
    signed_in.unwrap();
    assert_eq!(
        idp.jwks_calls(),
        jwks_before + 2,
        "one forced fetch beyond the daily refresh"
    );
    assert_eq!(
        idp.token_calls(),
        tokens_before + 1,
        "the code is exchanged once"
    );
}

#[tokio::test]
async fn forced_refreshes_are_spaced_a_minute_apart() {
    let (_dir, idp, provider) = setup().await;
    let t0 = Instant::now();
    sign_in(&idp, &provider, t0).await.unwrap();
    idp.rotate_key();
    sign_in(&idp, &provider, t0 + Duration::from_secs(1))
        .await
        .unwrap();
    idp.rotate_key();
    assert_eq!(
        sign_in(&idp, &provider, t0 + Duration::from_secs(30))
            .await
            .unwrap_err(),
        ProviderError::Refused,
        "a second forced refresh within 60 s is not made"
    );
    sign_in(&idp, &provider, t0 + Duration::from_secs(62))
        .await
        .unwrap();
}

#[tokio::test]
async fn warm_reports_an_unreachable_provider_and_a_later_call_recovers() {
    let (_dir, idp, provider) = setup().await;
    idp.set_fault(Fault::Unavailable);
    assert_eq!(
        provider.warm().await.unwrap_err(),
        ProviderError::Unavailable
    );
    idp.set_fault(Fault::None);
    assert_eq!(
        provider
            .authorize_url_at(Instant::now(), REDIRECT, "s", "n", VERIFIER)
            .await
            .unwrap_err(),
        ProviderError::Unavailable,
        "within 10 s of the failed probe nothing is fetched"
    );
    provider
        .authorize_url_at(
            Instant::now() + Duration::from_secs(11),
            REDIRECT,
            "s",
            "n",
            VERIFIER,
        )
        .await
        .unwrap();
}

// Runs `scenario` against a fresh mock IdP and provider on a current-thread runtime, so every
// event lands in this thread's capture, and returns the WARN lines it logged. None may name
// the client secret, the verifier, an IdP code or the issuer's address.
fn warns_during(scenario: impl AsyncFnOnce(&MockIdp, &Provider)) -> Vec<String> {
    let mut address = String::new();
    let text = crate::logs::captured_logs(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (_dir, idp, provider) = setup().await;
            address = idp.issuer().trim_start_matches("http://").to_owned();
            scenario(&idp, &provider).await;
        });
    });
    let warns: Vec<String> = text
        .lines()
        .filter(|line| line.contains(" WARN "))
        .map(str::to_owned)
        .collect();
    for line in &warns {
        for secret in [CLIENT_SECRET, VERIFIER, "idp-code-", address.as_str()] {
            assert!(!line.contains(secret), "{secret} in a warning: {line}");
        }
    }
    warns
}

// Each failed call logs exactly one warning, and it carries the call's own reason.
fn assert_one_warning(warns: &[String], reason: &str) {
    assert_eq!(warns.len(), 1, "one warning per failure: {warns:#?}");
    assert!(warns[0].contains(reason), "{reason} is named: {warns:#?}");
}

#[test]
fn an_unreachable_discovery_warns_once() {
    let warns = warns_during(async |idp: &MockIdp, provider: &Provider| {
        idp.set_fault(Fault::Unavailable);
        let err = provider
            .authorize_url_at(Instant::now(), REDIRECT, "s", "n", VERIFIER)
            .await
            .unwrap_err();
        assert_eq!(err, ProviderError::Unavailable, "no cached copy");
    });
    assert_one_warning(&warns, "reason=\"discovery\"");
}

#[test]
fn a_failed_startup_probe_warns_once() {
    let warns = warns_during(async |idp: &MockIdp, provider: &Provider| {
        idp.set_fault(Fault::Unavailable);
        let err = provider.warm().await.unwrap_err();
        assert_eq!(err, ProviderError::Unavailable, "the probe fails");
    });
    assert_one_warning(&warns, "reason=\"discovery\"");
}

// Inside the pause after a failed fetch the call is refused without a fetch, and the
// failure it repeats was already logged, so it adds no warning of its own.
#[test]
fn a_call_inside_the_discovery_pause_is_unavailable_without_a_new_warning() {
    let warns = warns_during(async |idp: &MockIdp, provider: &Provider| {
        idp.set_fault(Fault::DiscoveryUnavailable);
        let t0 = Instant::now();
        for (at, why) in [(0, "the failed fetch"), (5, "inside the pause")] {
            let err = provider
                .authorize_url_at(t0 + Duration::from_secs(at), REDIRECT, "s", "n", VERIFIER)
                .await
                .unwrap_err();
            assert_eq!(err, ProviderError::Unavailable, "{why}");
        }
        assert_eq!(
            idp.discovery_calls(),
            1,
            "nothing is fetched inside the pause"
        );
    });
    assert_one_warning(&warns, "reason=\"discovery\"");
}

#[test]
fn a_failed_daily_refresh_warns_once_and_keeps_the_stale_copy() {
    let warns = warns_during(async |idp: &MockIdp, provider: &Provider| {
        let t0 = Instant::now();
        provider
            .authorize_url_at(t0, REDIRECT, "s", "n", VERIFIER)
            .await
            .unwrap();
        idp.set_fault(Fault::Unavailable);
        provider
            .authorize_url_at(
                t0 + DAY + Duration::from_secs(1),
                REDIRECT,
                "s",
                "n",
                VERIFIER,
            )
            .await
            .unwrap();
    });
    assert_one_warning(&warns, "keeping the cached copy");
}

#[test]
fn a_failed_exchange_warns_once() {
    let warns = warns_during(async |_idp: &MockIdp, provider: &Provider| {
        let now = Instant::now();
        provider
            .authorize_url_at(now, REDIRECT, "s", "n", VERIFIER)
            .await
            .unwrap();
        let err = provider
            .sign_in_at(now, REDIRECT, "never-issued", VERIFIER, "n")
            .await
            .unwrap_err();
        assert_eq!(err, ProviderError::Refused, "the IdP refuses the code");
    });
    assert_one_warning(&warns, "reason=\"exchange\"");
}

#[test]
fn a_token_that_does_not_verify_warns_once() {
    let warns = warns_during(async |idp: &MockIdp, provider: &Provider| {
        idp.set_fault(Fault::WrongNonce);
        let err = sign_in(idp, provider, Instant::now()).await.unwrap_err();
        assert_eq!(err, ProviderError::Refused, "the nonce differs");
    });
    assert_one_warning(&warns, "reason=\"claims\"");
}

#[test]
fn a_forced_refresh_refused_by_spacing_warns_once() {
    let warns = warns_during(async |idp: &MockIdp, provider: &Provider| {
        let t0 = Instant::now();
        sign_in(idp, provider, t0).await.unwrap();
        idp.rotate_key();
        sign_in(idp, provider, t0 + Duration::from_secs(1))
            .await
            .unwrap();
        idp.rotate_key();
        let err = sign_in(idp, provider, t0 + Duration::from_secs(30))
            .await
            .unwrap_err();
        assert_eq!(err, ProviderError::Refused, "within 60 s of the last");
    });
    assert_one_warning(&warns, "reason=\"refresh_spacing\"");
}

#[test]
fn a_forced_refresh_whose_fetch_fails_warns_once() {
    let warns = warns_during(async |idp: &MockIdp, provider: &Provider| {
        let t0 = Instant::now();
        sign_in(idp, provider, t0).await.unwrap();
        idp.rotate_key();
        idp.set_fault(Fault::DiscoveryUnavailable);
        let err = sign_in(idp, provider, t0 + Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(err, ProviderError::Refused, "the refetch fails");
        assert_eq!(idp.token_calls(), 2, "the second code was exchanged");
    });
    assert_one_warning(&warns, "reason=\"refresh_failed\"");
}
