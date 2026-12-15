//! `potluck serve` flags become a validated `Config`. Every test passes its flags
//! explicitly, since clap also reads `POTLUCK_*` from the environment; a shell that
//! exports `POTLUCK_PUBLIC_URL` makes `public_url_is_required` fail.

use std::net::SocketAddr;
use std::path::Path;

use clap::Parser;
use potluck::config::ConfigError;

use crate::common::{config_for, config_listening_on, parse_config};

#[test]
fn defaults_match_the_spec() {
    let config = parse_config(&["--public-url", "http://127.0.0.1:8080"]).unwrap();
    assert_eq!(
        config.listen(),
        "127.0.0.1:8080".parse::<SocketAddr>().unwrap()
    );
    assert_eq!(
        config.data(),
        std::path::absolute("./data").unwrap(),
        "data is stored absolute"
    );
    assert_eq!(config.git(), Path::new("git"));
    assert_eq!(config.max_push_bytes(), 100 * 1024 * 1024);
    assert_eq!(config.log(), "info");
    assert_eq!(config.public_url(), "http://127.0.0.1:8080");
    assert_eq!(config.audit_retention_days(), 365);
    assert_eq!(config.audit_failed_retention_days(), 30);
}

#[test]
fn derived_paths_live_under_data() {
    let config = parse_config(&[
        "--data",
        "/srv/potluck",
        "--public-url",
        "https://p.example.com",
    ])
    .unwrap();
    assert_eq!(config.db_path(), Path::new("/srv/potluck/server.db"));
    assert_eq!(config.repos_dir(), Path::new("/srv/potluck/repos"));
    assert_eq!(config.hooks_dir(), Path::new("/srv/potluck/hooks"));
    assert_eq!(config.admin_socket(), Path::new("/srv/potluck/admin.sock"));
    assert_eq!(config.lock_path(), Path::new("/srv/potluck/server.lock"));
}

#[test]
fn every_flag_is_read() {
    let config = parse_config(&[
        "--listen",
        "0.0.0.0:9000",
        "--data",
        "/tmp/x",
        "--public-url",
        "https://p.example.com",
        "--git",
        "/usr/bin/git",
        "--max-push-bytes",
        "1024",
        "--log",
        "debug",
        "--audit-retention-days",
        "0",
        "--audit-failed-retention-days",
        "7",
    ])
    .unwrap();
    assert_eq!(
        config.listen(),
        "0.0.0.0:9000".parse::<SocketAddr>().unwrap()
    );
    assert_eq!(config.git(), Path::new("/usr/bin/git"));
    assert_eq!(config.max_push_bytes(), 1024);
    assert_eq!(config.log(), "debug");
    assert_eq!(config.audit_retention_days(), 0);
    assert_eq!(config.audit_failed_retention_days(), 7);
}

#[test]
fn loopback_http_is_allowed() {
    for url in [
        "http://127.0.0.1:8080",
        "http://localhost:8080",
        "http://[::1]:8080",
        "http://127.5.5.5",
    ] {
        parse_config(&["--public-url", url]).unwrap_or_else(|e| panic!("{url}: {e}"));
    }
}

#[test]
fn non_loopback_http_is_refused_without_insecure_http() {
    let err = parse_config(&["--public-url", "http://team.example.com"]).unwrap_err();
    assert!(
        matches!(err, ConfigError::InsecurePublicUrl { .. }),
        "got {err:?}"
    );
    assert!(
        err.to_string().contains("--insecure-http"),
        "the message names the escape hatch: {err}"
    );
    parse_config(&["--public-url", "http://team.example.com", "--insecure-http"]).unwrap();
}

#[test]
fn https_is_allowed_on_any_host() {
    parse_config(&["--public-url", "https://team.example.com"]).unwrap();
}

#[test]
fn other_schemes_are_refused() {
    let err = parse_config(&["--public-url", "ftp://team.example.com"]).unwrap_err();
    assert!(
        matches!(err, ConfigError::UnsupportedScheme { .. }),
        "got {err:?}"
    );
}

#[test]
fn malformed_urls_and_queries_are_refused() {
    let err = parse_config(&["--public-url", "not a url"]).unwrap_err();
    assert!(
        matches!(err, ConfigError::InvalidPublicUrl { .. }),
        "got {err:?}"
    );
    let err = parse_config(&["--public-url", "https://p.example.com/?x=1"]).unwrap_err();
    assert!(
        matches!(err, ConfigError::InvalidPublicUrl { .. }),
        "got {err:?}"
    );
}

#[test]
fn trailing_slashes_are_trimmed_and_a_path_prefix_is_kept() {
    let config = parse_config(&["--public-url", "https://p.example.com/"]).unwrap();
    assert_eq!(config.public_url(), "https://p.example.com");
    let config = parse_config(&["--public-url", "https://p.example.com/potluck/"]).unwrap();
    assert_eq!(config.public_url(), "https://p.example.com/potluck");
}

#[test]
fn trailing_whitespace_is_not_stored() {
    let config = parse_config(&["--public-url", "https://p.example.com/potluck "]).unwrap();
    assert_eq!(config.public_url(), "https://p.example.com/potluck");
}

#[test]
fn credentials_in_the_public_url_are_refused_and_not_echoed() {
    let err = parse_config(&["--public-url", "https://alice:s3cretpw@p.example.com"]).unwrap_err();
    assert!(
        matches!(err, ConfigError::PublicUrlHasCredentials),
        "got {err:?}"
    );
    let text = format!("{err} {err:?}");
    assert!(!text.contains("alice"), "the username leaked: {text}");
    assert!(!text.contains("s3cretpw"), "the password leaked: {text}");
}

#[test]
fn credentials_in_an_unparsable_public_url_are_not_echoed() {
    let err = parse_config(&["--public-url", "https://alice:pw@host:99999"]).unwrap_err();
    assert!(
        matches!(err, ConfigError::InvalidPublicUrl { .. }),
        "got {err:?}"
    );
    let text = format!("{err} {err:?}");
    assert!(!text.contains("alice"), "the username leaked: {text}");
    assert!(!text.contains("pw"), "the password leaked: {text}");
}

#[test]
fn credentials_are_not_echoed_whichever_check_refuses_the_url() {
    for (url, password) in [
        ("https://alice:p/w@host", "p/w"),
        ("https://alice:p?w@host", "p?w"),
        ("https://alice:p#w@host", "p#w"),
        ("//alice:pw@host", "pw"),
        ("alice:pw@host", "pw"),
        ("alice:pw@x://host", "pw"),
    ] {
        let err = parse_config(&["--public-url", url]).unwrap_err();
        let text = format!("{err} {err:?}");
        assert!(
            !text.contains("alice"),
            "{url}: the username leaked: {text}"
        );
        assert!(
            !text.contains(password),
            "{url}: the password leaked: {text}"
        );
    }
}

#[test]
fn a_username_alone_in_the_public_url_is_refused() {
    let err = parse_config(&["--public-url", "http://alice@team.example.com"]).unwrap_err();
    assert!(
        matches!(err, ConfigError::PublicUrlHasCredentials),
        "got {err:?}"
    );
}

#[test]
fn an_invalid_log_filter_is_refused() {
    let err = parse_config(&[
        "--public-url",
        "https://p.example.com",
        "--log",
        "nope=notalevel",
    ])
    .unwrap_err();
    assert!(matches!(err, ConfigError::InvalidLog { .. }), "got {err:?}");
}

#[test]
fn public_url_is_required() {
    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        serve: potluck::config::ServeArgs,
    }
    let err = Wrap::try_parse_from(["potluck"])
        .err()
        .expect("missing --public-url is an error");
    assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
}

#[test]
fn data_is_made_absolute_and_tmp_lives_under_it() {
    let config = parse_config(&[
        "--data",
        "rel/data",
        "--public-url",
        "https://p.example.com",
    ])
    .unwrap();
    assert!(config.data().is_absolute(), "{}", config.data().display());
    assert!(
        config.data().ends_with("rel/data"),
        "{}",
        config.data().display()
    );
    assert_eq!(config.hooks_dir(), config.data().join("hooks"));
    assert_eq!(config.tmp_dir(), config.data().join("tmp"));
    assert!(config.hooks_dir().is_absolute());
    let config = parse_config(&[
        "--data",
        "/srv/potluck",
        "--public-url",
        "https://p.example.com",
    ])
    .unwrap();
    assert_eq!(config.tmp_dir(), Path::new("/srv/potluck/tmp"));
}

#[test]
fn trusted_proxies_parse_cidrs_and_bare_addresses() {
    let config = parse_config(&[
        "--public-url",
        "https://p.example.com",
        "--trusted-proxies",
        "10.0.0.0/8,192.168.1.5, fd00::/8,",
    ])
    .unwrap();
    assert!(config.trusts_proxy("10.1.2.3".parse().unwrap()));
    assert!(
        config.trusts_proxy("192.168.1.5".parse().unwrap()),
        "a bare address is itself"
    );
    assert!(!config.trusts_proxy("192.168.1.6".parse().unwrap()));
    assert!(
        config.trusts_proxy("fd00::1".parse().unwrap()),
        "spaces around entries are trimmed"
    );
    assert!(!config.trusts_proxy("127.0.0.1".parse().unwrap()));
}

#[test]
fn an_ipv4_mapped_ipv6_peer_matches_ipv4_cidrs() {
    let config = parse_config(&[
        "--public-url",
        "https://p.example.com",
        "--trusted-proxies",
        "10.0.0.0/8",
    ])
    .unwrap();
    assert!(config.trusts_proxy("::ffff:10.1.2.3".parse().unwrap()));
    assert!(!config.trusts_proxy("::ffff:192.168.1.1".parse().unwrap()));
    assert!(!config.trusts_proxy("fd00::1".parse().unwrap()));
}

#[test]
fn no_proxy_is_trusted_by_default() {
    let config = parse_config(&["--public-url", "https://p.example.com"]).unwrap();
    assert!(!config.trusts_proxy("127.0.0.1".parse().unwrap()));
    assert!(!config.trusts_proxy("10.0.0.1".parse().unwrap()));
}

#[test]
fn a_bad_trusted_proxy_entry_is_refused() {
    for bad in ["10.0.0.0/33", "proxy.example.com", "10.0.0/8", "fd00::/129"] {
        let err = parse_config(&[
            "--public-url",
            "https://p.example.com",
            "--trusted-proxies",
            bad,
        ])
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidTrustedProxy { .. }),
            "{bad}: got {err:?}"
        );
        assert!(err.to_string().contains(bad), "{err}");
    }
}

#[test]
fn config_listening_on_takes_the_address_and_config_for_asks_for_port_zero() {
    let dir = tempfile::tempdir().unwrap();
    let addr: SocketAddr = "127.0.0.1:4321".parse().unwrap();
    let config = config_listening_on(dir.path(), addr);
    assert_eq!(config.listen(), addr);
    assert_eq!(config.db_path(), dir.path().join("server.db"));
    assert_eq!(config_for(dir.path()).listen().port(), 0);
}

#[test]
fn the_git_run_limit_defaults_to_thirty_minutes_and_is_read() {
    let config = parse_config(&["--public-url", "http://127.0.0.1:8080"]).unwrap();
    assert_eq!(
        config.git_max_runtime(),
        std::time::Duration::from_secs(1800)
    );
    let config = parse_config(&[
        "--public-url",
        "http://127.0.0.1:8080",
        "--git-max-runtime-secs",
        "90",
    ])
    .unwrap();
    assert_eq!(config.git_max_runtime(), std::time::Duration::from_secs(90));
}

#[test]
fn a_zero_git_run_limit_is_refused() {
    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        serve: potluck::config::ServeArgs,
    }
    let err = Wrap::try_parse_from([
        "potluck",
        "--public-url",
        "http://127.0.0.1:8080",
        "--git-max-runtime-secs",
        "0",
    ])
    .err()
    .expect("zero is refused");
    assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
}

#[test]
fn serve_help_lists_the_git_run_limit() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_potluck"))
        .args(["serve", "--help"])
        .env_clear()
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    for needle in [
        "--git-max-runtime-secs",
        "POTLUCK_GIT_MAX_RUNTIME_SECS",
        "1800",
    ] {
        assert!(text.contains(needle), "help lacks {needle}: {text}");
    }
}

#[test]
fn an_admin_socket_path_over_the_limit_is_refused_with_its_length() {
    // "/" + 92 bytes + "/admin.sock" is 104 bytes, one over the limit.
    let data = format!("/{}", "a".repeat(92));
    let err = parse_config(&["--data", &data, "--public-url", "https://p.example.com"])
        .unwrap()
        .check_admin_socket()
        .unwrap_err();
    match &err {
        ConfigError::AdminSocketPathTooLong { path, len, max } => {
            assert_eq!(path, &Path::new(&data).join("admin.sock"));
            assert_eq!(*len, 104);
            assert_eq!(*max, 103);
        }
        other => panic!("got {other:?}"),
    }
    let text = err.to_string();
    assert!(text.contains(&data), "{text}");
    assert!(text.contains("104"), "{text}");
    assert!(text.contains("103"), "{text}");
    assert!(text.contains("--data"), "{text}");
    assert!(!text.contains("SUN_LEN"), "{text}");
}

#[test]
fn an_admin_socket_path_at_the_limit_is_accepted() {
    let data = format!("/{}", "a".repeat(91));
    let config = parse_config(&["--data", &data, "--public-url", "https://p.example.com"]).unwrap();
    assert_eq!(config.admin_socket().as_os_str().len(), 103);
    config.check_admin_socket().unwrap();
}

#[test]
fn a_multibyte_data_dir_is_measured_in_bytes() {
    // 46 two-byte chars: 93 bytes of --data, 104 bytes of socket path, 58 chars.
    let data = format!("/{}", "\u{e9}".repeat(46));
    let err = parse_config(&["--data", &data, "--public-url", "https://p.example.com"])
        .unwrap()
        .check_admin_socket()
        .unwrap_err();
    assert!(
        matches!(err, ConfigError::AdminSocketPathTooLong { len: 104, .. }),
        "got {err:?}"
    );
}

#[test]
fn a_relative_data_dir_is_measured_absolute() {
    // 95 + "/admin.sock" is over the limit before any working directory is prefixed.
    let data = "r".repeat(95);
    let err = parse_config(&["--data", &data, "--public-url", "https://p.example.com"])
        .unwrap()
        .check_admin_socket()
        .unwrap_err();
    let ConfigError::AdminSocketPathTooLong { path, len, .. } = &err else {
        panic!("got {err:?}");
    };
    assert!(path.is_absolute(), "{}", path.display());
    assert_eq!(*len, path.as_os_str().len());
    assert!(*len > 95 + "/admin.sock".len(), "{len}");
}

#[test]
fn an_ipv4_mapped_cidr_matches_the_ipv4_peers_it_maps() {
    let config = parse_config(&[
        "--public-url",
        "https://p.example.com",
        "--trusted-proxies",
        "::ffff:10.0.0.0/104, ::ffff:192.168.1.5",
    ])
    .unwrap();
    assert!(
        config.trusts_proxy("10.0.0.5".parse().unwrap()),
        "a mapped CIDR covers the IPv4 peers it maps"
    );
    assert!(
        config.trusts_proxy("::ffff:10.9.9.9".parse().unwrap()),
        "and their mapped form"
    );
    assert!(
        config.trusts_proxy("192.168.1.5".parse().unwrap()),
        "a bare mapped address is its IPv4 host"
    );
    assert!(!config.trusts_proxy("11.0.0.1".parse().unwrap()));
    assert!(!config.trusts_proxy("192.168.1.6".parse().unwrap()));
}

#[test]
fn an_ipv6_range_wider_than_the_mapped_block_never_trusts_ipv4_peers() {
    let config = parse_config(&[
        "--public-url",
        "https://p.example.com",
        "--trusted-proxies",
        "::/0",
    ])
    .unwrap();
    assert!(config.trusts_proxy("fd00::1".parse().unwrap()));
    assert!(
        !config.trusts_proxy("10.0.0.1".parse().unwrap()),
        "::/0 names IPv6 peers only"
    );
}

#[test]
fn a_mapped_address_under_a_prefix_below_96_never_trusts_ipv4_peers() {
    // Each range is parsed alone so a failure names the entry that widened trust.
    for range in ["::ffff:10.0.0.0/88", "::ffff:0:0/80"] {
        let config = parse_config(&[
            "--public-url",
            "https://p.example.com",
            "--trusted-proxies",
            range,
        ])
        .unwrap();
        assert!(
            !config.trusts_proxy("10.0.0.1".parse().unwrap()),
            "{range}: a range wider than the mapped block names IPv6 peers only"
        );
    }
}

#[test]
fn the_daily_update_check_is_on_unless_turned_off() {
    let on = parse_config(&["--public-url", "http://127.0.0.1:8080"]).unwrap();
    assert!(on.update_check());
    let off =
        parse_config(&["--public-url", "http://127.0.0.1:8080", "--no-update-check"]).unwrap();
    assert!(!off.update_check());
}

#[test]
fn metrics_listen_is_off_by_default_and_parses() {
    let off = parse_config(&["--public-url", "http://127.0.0.1:8080"]).unwrap();
    assert_eq!(off.metrics_listen(), None);
    let on = parse_config(&[
        "--public-url",
        "http://127.0.0.1:8080",
        "--metrics-listen",
        "127.0.0.1:9464",
    ])
    .unwrap();
    assert_eq!(
        on.metrics_listen(),
        Some("127.0.0.1:9464".parse::<SocketAddr>().unwrap())
    );
}

#[test]
fn metrics_listen_equal_to_listen_is_refused_unless_both_are_port_zero() {
    let err = parse_config(&[
        "--public-url",
        "http://127.0.0.1:8080",
        "--listen",
        "127.0.0.1:8080",
        "--metrics-listen",
        "127.0.0.1:8080",
    ])
    .unwrap_err();
    assert!(
        matches!(err, ConfigError::MetricsListenClash { .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("--metrics-listen"), "{err}");
    parse_config(&[
        "--public-url",
        "http://127.0.0.1:8080",
        "--listen",
        "127.0.0.1:0",
        "--metrics-listen",
        "127.0.0.1:0",
    ])
    .expect("two ephemeral ports never clash");
}

/// Runs `serve` with `vars` over a data dir that cannot be created, so it parses its options
/// and then stops, and returns what it printed.
fn serve_until_the_data_dir(public_url: &str, vars: &[(&str, &str)]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_potluck"))
        .args([
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--public-url",
            public_url,
        ])
        .arg("--data")
        .arg(file.join("data"))
        .env_clear()
        .envs(vars.iter().copied())
        .output()
        .unwrap();
    assert!(!out.status.success(), "a file is no data dir");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

// Compose files write booleans as 1, true, yes or on; clap's own bool reads only true and false.
#[test]
fn boolean_options_read_the_usual_spellings_from_the_environment() {
    for name in [
        "POTLUCK_INSECURE_HTTP",
        "POTLUCK_OIDC_JIT",
        "POTLUCK_UPDATE_CHECK",
    ] {
        for value in ["1", "0", "true", "false", "yes", "no", "on", "off"] {
            let text = serve_until_the_data_dir("http://127.0.0.1:8080", &[(name, value)]);
            assert!(!text.contains("invalid value"), "{name}={value}: {text}");
        }
        let text = serve_until_the_data_dir("http://127.0.0.1:8080", &[(name, "maybe")]);
        assert!(text.contains("invalid value"), "{name}=maybe: {text}");
    }
}

#[test]
fn insecure_http_from_the_environment_decides_the_public_url_check() {
    let url = "http://team.example.com";
    for off in ["0", "false"] {
        let text = serve_until_the_data_dir(url, &[("POTLUCK_INSECURE_HTTP", off)]);
        assert!(
            text.contains("--insecure-http") && !text.contains("invalid value"),
            "{off}: {text}"
        );
    }
    for on in ["1", "true"] {
        let text = serve_until_the_data_dir(url, &[("POTLUCK_INSECURE_HTTP", on)]);
        assert!(!text.contains("--insecure-http"), "{on}: {text}");
    }
}

// The hook runs git from inside a repository, so a path with a directory in it must not depend
// on where the server was started. A bare name is still looked up on PATH.
#[test]
fn a_relative_git_path_is_made_absolute_and_a_bare_name_is_kept() {
    let base = ["--public-url", "http://127.0.0.1:8080"];
    let with = |git: &str| parse_config(&[base[0], base[1], "--git", git]).unwrap();
    assert_eq!(with("git").git(), std::path::Path::new("git"));
    let relative = with("tools/git");
    assert_eq!(
        relative.git(),
        std::env::current_dir().unwrap().join("tools/git")
    );
    assert_eq!(
        with("/usr/bin/git").git(),
        std::path::Path::new("/usr/bin/git")
    );
}
