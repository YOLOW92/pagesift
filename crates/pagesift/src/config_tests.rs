//! `config.rs` 的单元测试。

use super::*;

#[test]
fn itna_is_opt_in_and_passed_to_scraper() {
    let default: Config = toml::from_str("").unwrap();
    assert!(!default.itna.enabled);
    assert!(!default.scraper(false).unwrap().itna);
    let enabled: Config = toml::from_str("[itna]\nenabled = true").unwrap();
    assert!(enabled.scraper(false).unwrap().itna);
    assert!(toml::from_str::<Config>("[itna]\nenabeld = true").is_err());
}

/// `api()` 会解析 `api_keys` 里引用的环境变量；测试里只看 keys、限额和 webhook。
fn cfg_without_env_keys(cfg: &Config) -> pagesift_api::Config {
    let mut c = Config::default();
    c.server.limits = Limits {
        requests_per_minute: cfg.server.limits.requests_per_minute,
        max_concurrent_jobs: cfg.server.limits.max_concurrent_jobs,
        pages_per_day: cfg.server.limits.pages_per_day,
    };
    c.server.keys = cfg
        .server
        .keys
        .iter()
        .map(|k| ApiKey {
            key: k.key.clone(),
            name: k.name.clone(),
            account: k.account.clone(),
            requests_per_minute: k.requests_per_minute,
            max_concurrent_jobs: k.max_concurrent_jobs,
            pages_per_day: k.pages_per_day,
        })
        .collect();
    c.server.webhook.max_attempts = cfg.server.webhook.max_attempts;
    c.api().unwrap()
}

#[test]
fn parses_a_full_config_and_rejects_browser_like_user_agents() {
    let cfg: Config = toml::from_str(
        r#"
        [server]
        port = 4000
        api_keys = ["k1", { env = "PAGESIFT_TEST_KEY_UNSET" }]

        [server.limits]
        requests_per_minute = 600

        [[server.keys]]
        key = "team-a-key"
        name = "team-a"
        requests_per_minute = 60
        max_concurrent_jobs = 2
        pages_per_day = 5000

        [server.webhook]
        max_attempts = 3

        [log]
        format = "json"

        [fetch]
        user_agent = "acme-bot/1.0 (+https://acme.example/bot)"
        timeout_secs = 20
        allow_hosts = ["docs.internal"]

        [[egress]]
        name = "tunnel-a"
        proxy = "socks5://127.0.0.1:1081"

        [policy]
        interval_ms = 500
        allow_crawl_ignore_robots = true

        [browser]
        max_browsers = 1

        [cache]
        enabled = false

        [[credentials]]
        host = "partner.example"
        headers = { Authorization = "Bearer abc" }
        cookies = { session = { env = "HOME" } }

        [llm]
        base_url = "http://localhost:11434/v1"
        model = "qwen3"
        "#,
    )
    .unwrap();
    assert_eq!(cfg.server.port, Some(4000));
    assert!(cfg.api_keys().is_err(), "unset env secret is an error");
    let k = &cfg.server.keys[0];
    assert_eq!(k.name.as_deref(), Some("team-a"));
    assert_eq!(k.pages_per_day, Some(5000));
    let api = cfg_without_env_keys(&cfg);
    assert_eq!(api.key_limits["team-a-key"].max_concurrent_jobs, Some(2));
    assert_eq!(api.default_limits.requests_per_minute, Some(600));
    assert_eq!(api.webhook.max_attempts, 3);
    assert!(!api.webhook.ssrf.allow_private_network);
    assert_eq!(cfg.server.limits.requests_per_minute, Some(600));
    assert_eq!(cfg.server.webhook.max_attempts, Some(3));
    if std::env::var_os("PAGESIFT_LOG_FORMAT").is_none() {
        assert!(cfg.log_json().unwrap());
    }
    let sc = cfg.scraper(true).unwrap();
    assert!(sc.store.is_none(), "cache disabled");
    assert_eq!(sc.fetcher.credentials.len(), 1);
    assert_eq!(sc.policy.rate.default_interval, Duration::from_millis(500));
    assert!(sc.policy.allow_crawl_ignore_robots);
    assert_eq!(sc.llm.as_ref().unwrap().model, "qwen3");
    assert_eq!(sc.fetcher.ssrf.allow_hosts, ["docs.internal"]);
    assert_eq!(
        sc.egress,
        [(
            "tunnel-a".to_string(),
            "socks5://127.0.0.1:1081".to_string()
        )]
    );
    let dup: Config = toml::from_str(
        "[[egress]]\nname = \"a\"\nproxy = \"socks5://h:1\"\n[[egress]]\nname = \"a\"\nproxy = \"socks5://h:2\"",
    )
    .unwrap();
    assert!(dup.scraper(false).is_err(), "duplicate egress names");
    // 旧配置没有 class：缺省 direct；direct 可以不写代理；其他类别必须有代理
    assert_eq!(
        sc.egress_classes.get("tunnel-a"),
        Some(&pagesift_policy::EgressClass::Direct)
    );
    let classes: Config = toml::from_str(
        "[[egress]]\nname = \"dc\"\nproxy = \"http://h:1\"\nclass = \"datacenter\"\n[[egress]]\nname = \"home\"\nclass = \"direct\"",
    )
    .unwrap();
    let csc = classes.scraper(false).unwrap();
    assert_eq!(
        csc.egress,
        [
            ("dc".to_string(), "http://h:1".to_string()),
            ("home".to_string(), String::new())
        ]
    );
    assert_eq!(
        csc.egress_classes.get("dc"),
        Some(&pagesift_policy::EgressClass::Datacenter)
    );
    let no_proxy: Config = toml::from_str("[[egress]]\nname = \"m\"\nclass = \"mobile\"").unwrap();
    assert!(
        no_proxy.scraper(false).is_err(),
        "mobile egress needs a proxy"
    );
    assert!(
        toml::from_str::<Config>(
            "[[egress]]\nname = \"x\"\nproxy = \"http://h:1\"\nclass = \"satellite\""
        )
        .is_err()
    );

    let bad: Config =
        toml::from_str("[fetch]\nuser_agent = \"Mozilla/5.0 (Windows NT 10.0)\"").unwrap();
    assert!(bad.scraper(false).is_err());
    assert!(
        toml::from_str::<Config>("[fetch]\nstealth = true").is_err(),
        "unknown keys are rejected"
    );
}

#[test]
fn browser_fingerprint_is_off_unless_named() {
    let off: Config = toml::from_str("").unwrap();
    assert_eq!(
        off.scraper(false).unwrap().fetcher.browser_fingerprint,
        None
    );
    let on: Config = toml::from_str("[fetch]\nbrowser_fingerprint = \"chrome\"").unwrap();
    let on = on.scraper(false).unwrap();
    assert_eq!(
        on.fetcher.browser_fingerprint,
        Some(pagesift_net::FingerprintProfile::Chrome156)
    );
    // robots.txt 的匹配依据不变
    assert_eq!(
        pagesift_net::product_token(&on.fetcher.user_agent),
        "pagesift"
    );
    let bad: Config = toml::from_str("[fetch]\nbrowser_fingerprint = \"netscape\"").unwrap();
    let error = bad.scraper(false).map(|_| ()).unwrap_err().to_string();
    assert!(error.contains("browser_fingerprint"), "{error}");
}

#[test]
fn example_config_parses() {
    let cfg: Config = toml::from_str(include_str!("../../../docs/pagesift.example.toml")).unwrap();
    assert_eq!(cfg.server.persist_jobs, Some(true));
}

#[test]
fn default_config_path_follows_xdg_and_home() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let home = base.join("home");
    let xdg = base.join("xdg");

    assert_eq!(
        config_base(Some(&xdg), Some(&home), None, None, false),
        Some(xdg.clone())
    );
    // 相对 XDG 不是合法 base，回退 HOME。
    assert_eq!(
        config_base(Some(Path::new("relative")), Some(&home), None, None, false),
        Some(home.join(".config"))
    );
    // 空/相对 HOME 当作未设置。
    assert_eq!(
        config_base(None, Some(Path::new("")), None, None, false),
        None
    );
    assert_eq!(
        config_base(None, Some(Path::new("relative")), None, None, false),
        None
    );
}

#[test]
fn default_config_path_on_windows_uses_appdata_then_profile() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let appdata = base.join("appdata");
    let profile = base.join("profile");

    assert_eq!(
        config_base(None, None, Some(&appdata), Some(&profile), true),
        Some(appdata.clone())
    );
    assert_eq!(
        config_base(None, None, None, Some(&profile), true),
        Some(profile.join(".config"))
    );
    assert_eq!(config_base(None, None, None, None, true), None);
}

#[test]
fn load_resolved_reads_the_default_file_and_records_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pagesift.toml");
    std::fs::write(&path, "[server]\nport = 3999\n").unwrap();

    let cfg = Config::load_resolved(None, None, Some(path.clone())).unwrap();
    assert_eq!(cfg.server.port, Some(3999));
    assert_eq!(cfg.source(), Some(path.as_path()));
    assert!(!cfg.config_files_disabled());
}

#[test]
fn missing_default_file_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    let cfg = Config::load_resolved(None, None, Some(path)).unwrap();
    assert_eq!(cfg.server.port, None);
    assert_eq!(cfg.source(), None);
}

#[test]
fn empty_pagesift_config_disables_default_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pagesift.toml");
    std::fs::write(&path, "[server]\nport = 3999\n").unwrap();

    let cfg = Config::load_resolved(None, Some(std::ffi::OsString::new()), Some(path)).unwrap();
    assert_eq!(cfg.server.port, None);
    assert_eq!(cfg.source(), None);
    assert!(cfg.config_files_disabled());
}

#[test]
fn explicit_config_wins_over_the_disable_switch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pagesift.toml");
    std::fs::write(&path, "[server]\nport = 3999\n").unwrap();

    let cfg = Config::load_resolved(Some(&path), Some(std::ffi::OsString::new()), None).unwrap();
    assert_eq!(cfg.server.port, Some(3999));
    assert_eq!(cfg.source(), Some(path.as_path()));
    assert!(!cfg.config_files_disabled());
}

#[test]
fn pagesift_config_env_path_is_used_before_the_default_path() {
    let dir = tempfile::tempdir().unwrap();
    let env_path = dir.path().join("env.toml");
    let default_path = dir.path().join("default.toml");
    std::fs::write(&env_path, "[server]\nport = 4001\n").unwrap();
    std::fs::write(&default_path, "[server]\nport = 4002\n").unwrap();

    let cfg = Config::load_resolved(
        None,
        Some(env_path.clone().into_os_string()),
        Some(default_path),
    )
    .unwrap();
    assert_eq!(cfg.server.port, Some(4001));
    assert_eq!(cfg.source(), Some(env_path.as_path()));
}

#[test]
fn missing_explicit_config_still_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    assert!(Config::load_resolved(Some(&path), None, None).is_err());
}

#[test]
fn server_timeouts_are_configurable_and_reject_zero() {
    let cfg: Config = toml::from_str(
        "[server.timeouts]\nheader_read_secs = 5\nupload_body_secs = 600\nrequest_secs = 900\n",
    )
    .unwrap();
    let t = cfg.api().unwrap().timeouts;
    let d = pagesift_api::Timeouts::default();
    assert_eq!(t.header_read, Duration::from_secs(5));
    assert_eq!(t.body, d.body);
    assert_eq!(t.upload_body, Duration::from_secs(600));
    assert_eq!(t.request, Duration::from_secs(900));
    assert_eq!(Config::default().api().unwrap().timeouts, d);

    let cfg: Config = toml::from_str("[server.timeouts]\nbody_secs = 0\n").unwrap();
    let err = cfg.api().unwrap_err().to_string();
    assert!(err.contains("server.timeouts.body_secs"), "{err}");
    assert!(toml::from_str::<Config>("[server.timeouts]\nbody = 3\n").is_err());
}

#[test]
fn limits_written_in_the_config_are_priors_and_hard_caps() {
    let cfg: Config = toml::from_str(
        "[fetch]\nmax_body_mb = 3\n[policy]\nper_host_concurrency = 5\nglobal_concurrency = 7\n",
    )
    .unwrap();
    let c = cfg.scraper(false).unwrap();
    assert_eq!(c.fetcher.max_body_bytes, 3 * 1024 * 1024);
    assert_eq!(c.policy.rate.per_host_concurrency, 5);
    assert_eq!(c.policy.rate.global_concurrency, 7);
    assert_eq!(c.policy.rate.global_ceiling, Some(7));

    // 没写的项：冷启动值是 0.81 的现值，全局并发没有用户上限（由 USL 控制器在安全余量内调整）
    let c = Config::default().scraper(false).unwrap();
    let d = pagesift_policy::RateLimitConfig::default();
    assert_eq!(c.policy.rate.global_concurrency, d.global_concurrency);
    assert_eq!(c.policy.rate.global_ceiling, None);
    assert_eq!(
        c.fetcher.max_body_bytes,
        pagesift_net::FetcherConfig::default().max_body_bytes
    );
}

#[test]
fn gpu_and_ocr_sections() {
    let cfg: Config = toml::from_str(
        "[gpu]\nmode = \"cuda:1\"\n[ocr]\nenabled = true\nquality = \"fast\"\nmodels_dir = \"/m\"\n",
    )
    .unwrap();
    assert_eq!(cfg.gpu.mode, GpuMode::Cuda(1));
    assert!(cfg.ocr.enabled);
    assert_eq!(cfg.ocr.quality, OcrQuality::Fast);
    assert_eq!(cfg.models_root().unwrap(), PathBuf::from("/m"));
    assert_eq!(
        cfg.ocr_models().unwrap().rec.repo,
        pagesift_ocr::models::V2_REC_MULTI.repo
    );
    // 打开时组装引擎但不碰网络和模型文件；默认关
    assert!(cfg.scraper(false).unwrap().ocr.is_some());
    let off = Config::default();
    assert_eq!(off.gpu.mode, GpuMode::Auto);
    assert!(off.scraper(false).unwrap().ocr.is_none());
    for bad in [
        "[gpu]\nmode = \"cuda:x\"\n",
        "[gpu]\nmode = \"metal\"\n",
        "[gpu]\nother = 1\n",
        "[ocr]\nquality = \"best\"\n",
        "[ocr]\nother = 1\n",
    ] {
        assert!(toml::from_str::<Config>(bad).is_err(), "{bad}");
    }
}

#[test]
fn server_keys_account_validation_and_conflict_rejection() {
    // Two keys with same display `name` and no `account` are valid and isolated.
    let ok_same_name: Config = toml::from_str(
        r#"
        [[server.keys]]
        key = "k1"
        name = "shared-label"
        pages_per_day = 10

        [[server.keys]]
        key = "k2"
        name = "shared-label"
        pages_per_day = 20
        "#,
    )
    .unwrap();
    let api = ok_same_name.api().unwrap();
    assert_eq!(api.key_limits["k1"].account, None);
    assert_eq!(api.key_limits["k2"].account, None);

    // Two keys sharing an explicit `account` with identical limits succeed.
    let ok_shared_acct: Config = toml::from_str(
        r#"
        [[server.keys]]
        key = "k1"
        name = "east"
        account = "acct-prod"
        pages_per_day = 100

        [[server.keys]]
        key = "k2"
        name = "west"
        account = "acct-prod"
        pages_per_day = 100
        "#,
    )
    .unwrap();
    let api_shared = ok_shared_acct.api().unwrap();
    assert_eq!(
        api_shared.key_limits["k1"].account.as_deref(),
        Some("acct-prod")
    );
    assert_eq!(
        api_shared.key_limits["k2"].account.as_deref(),
        Some("acct-prod")
    );

    // Conflicting limits on the same explicit `account` must be rejected.
    let bad_conflict: Config = toml::from_str(
        r#"
        [[server.keys]]
        key = "k1"
        account = "acct-prod"
        pages_per_day = 100

        [[server.keys]]
        key = "k2"
        account = "acct-prod"
        pages_per_day = 200
        "#,
    )
    .unwrap();
    assert!(bad_conflict.api().is_err());

    // Reserved prefixes (`key-`, `anonymous`, `__http_anon__`) are rejected.
    for reserved in ["key-abc", "anonymous", "__http_anon__123", "   "] {
        let cfg: Config = toml::from_str(&format!(
            "[[server.keys]]\nkey = \"k1\"\naccount = \"{reserved}\"\n"
        ))
        .unwrap();
        assert!(
            cfg.api().is_err(),
            "reserved account {reserved:?} must fail"
        );
    }

    // Duplicate `[[server.keys]]` for the same secret key with conflicting limits or account must fail.
    let dup_conflict: Config = toml::from_str(
        r#"
        [[server.keys]]
        key = "k-dup"
        account = "acct-a"
        pages_per_day = 10

        [[server.keys]]
        key = "k-dup"
        account = "acct-a"
        pages_per_day = 20
        "#,
    )
    .unwrap();
    assert!(
        dup_conflict.api().is_err(),
        "duplicate key with conflicting limits must be rejected"
    );
}
