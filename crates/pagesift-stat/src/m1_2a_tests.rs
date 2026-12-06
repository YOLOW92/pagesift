use crate::bocpd::GaussianBocpd;
use crate::change::{ChangeDetector, Shift, ShiryaevRoberts, sr_step};
use crate::codec::{DecodeError, Reader, Writer};
use crate::decide::{shadow_price, shadow_price_mmc};
use crate::limit::UslLimit;
use crate::moments::Moments;
use crate::shrink::{james_stein_means, shrink_normal_mean, shrink_normal_prior};
use crate::usl::Usl;
use crate::{Delta, Stat};

#[test]
fn fast_le_codec_handles_empty_unaligned_and_truncated_inputs() {
    let mut w = Writer::new();
    w.f64s(&[]);
    w.u64s(&[]);
    let f_vals = [0.0, -0.0, 1.5, -42.25, f64::INFINITY, f64::NAN];
    let u_vals = [0_u64, 1, 0x0123_4567_89AB_CDEF, u64::MAX];
    w.f64s(&f_vals);
    w.u64s(&u_vals);

    for offset in 0..8 {
        let mut padded = vec![0xAA_u8; offset];
        padded.extend_from_slice(w.as_slice());
        let mut r = Reader::new(&padded[offset..]);
        assert!(r.f64s().unwrap().is_empty());
        assert!(r.u64s().unwrap().is_empty());
        let got_f = r.f64s().unwrap();
        assert_eq!(got_f.len(), f_vals.len());
        for (a, b) in got_f.iter().zip(f_vals.iter()) {
            assert_eq!(a.to_bits(), b.to_bits());
        }
        assert_eq!(r.u64s().unwrap(), u_vals);
        assert!(r.is_empty());
    }

    // 截断与恶意超长前缀防 OOM
    let mut bad = Writer::new();
    bad.u32(u32::MAX);
    bad.u64(123);
    let mut r_bad = Reader::new(bad.as_slice());
    assert_eq!(r_bad.f64s(), Err(DecodeError::Truncated));

    let mut trunc = Writer::new();
    trunc.f64s(&[1.0, 2.0]);
    let raw = trunc.into_inner();
    let mut r_trunc = Reader::new(&raw[..raw.len() - 1]);
    assert_eq!(r_trunc.f64s(), Err(DecodeError::Truncated));
}

#[test]
fn shadow_price_mmc_matches_analytical_bounds_and_monotone_in_servers() {
    assert_eq!(shadow_price_mmc(0.0, 2.5, 4), 2.5);
    assert_eq!(shadow_price_mmc(-0.5, 2.5, 4), 2.5);
    assert_eq!(shadow_price_mmc(f64::NAN, 2.5, 4), 2.5);
    assert_eq!(shadow_price_mmc(1.0, 2.5, 4), f64::INFINITY);
    assert_eq!(shadow_price_mmc(1.5, 2.5, 4), f64::INFINITY);
    assert_eq!(shadow_price_mmc(0.5, -1.0, 4), 0.0);
    assert_eq!(shadow_price_mmc(0.5, f64::NAN, 4), 0.0);

    // c <= 1 退化为 M/M/1 shadow_price
    assert!((shadow_price_mmc(0.6, 0.2, 1) - shadow_price(0.6, 0.2)).abs() < 1e-12);
    assert!((shadow_price_mmc(0.6, 0.2, 0) - shadow_price(0.6, 0.2)).abs() < 1e-12);

    // M/M/2 解析解：ρ = 0.5 时 W_s = W / (1 - ρ²) = 4/3 W
    let mm2 = shadow_price_mmc(0.5, 3.0, 2);
    assert!((mm2 - 4.0).abs() < 1e-12, "got {mm2}");

    // 同利用率下服务台越多影子价格越低（单调递减趋近于 W）
    let p1 = shadow_price_mmc(0.75, 1.0, 1);
    let p2 = shadow_price_mmc(0.75, 1.0, 2);
    let p4 = shadow_price_mmc(0.75, 1.0, 4);
    let p16 = shadow_price_mmc(0.75, 1.0, 16);
    assert!(p1 > p2 && p2 > p4 && p4 > p16 && p16 > 1.0);

    // 超大服务台数不死循环且有限
    let p_huge = shadow_price_mmc(0.5, 1.0, 50_000);
    assert!(p_huge.is_finite() && (1.0..1.1).contains(&p_huge));
}

#[test]
fn usl_centering_forgetting_and_merge_are_accurate() {
    // 窄并发区间（1000..1020），验证中心化避免病态条件数
    let lambda = 10.0;
    let sigma = 0.02;
    let kappa = 0.0005;
    let x_true = |n: f64| lambda * n / (1.0 + sigma * (n - 1.0) + kappa * n * (n - 1.0));

    let mut usl = Usl::default();
    for k in 0..30 {
        let n = 1000.0 + k as f64;
        usl.push(n, x_true(n));
    }
    let fit = usl.fit(Delta::DEFAULT).expect("centered narrow-range fit");
    assert!((fit.lambda - lambda).abs() < 0.1, "got {}", fit.lambda);
    assert!((fit.kappa - kappa).abs() < 1e-5, "got {}", fit.kappa);

    // 动态重中心化 + 合并交换律/结合律
    let mut a = Usl::default();
    let mut b = Usl::default();
    for n in 1..=10 {
        a.push(n as f64, x_true(n as f64));
    }
    for n in 200..=210 {
        b.push(n as f64, x_true(n as f64));
    }
    let mut ab = a.clone();
    ab.merge(&b);
    let mut ba = b.clone();
    ba.merge(&a);
    let fab = ab.fit(Delta::DEFAULT).unwrap();
    let fba = ba.fit(Delta::DEFAULT).unwrap();
    assert!((fab.peak - fba.peak).abs() < 1e-6);
    assert!((fab.peak_lower - fba.peak_lower).abs() < 1e-6);

    // Usl 编解码往返与旧格式（仅 RegressionSums）向后兼容解码
    let mut w = Writer::new();
    ab.encode(&mut w);
    let decoded = Usl::decode(&mut Reader::new(w.as_slice())).unwrap();
    let fdec = decoded.fit(Delta::DEFAULT).unwrap();
    assert!((fdec.peak - fab.peak).abs() < 1e-9);

    // 遗忘机制验证：先在峰值 ≈ 8 的旧工况运行，随后切换至峰值 ≈ 32 的新工况
    let mut lim = UslLimit::with_forgetting(4.0, Delta::DEFAULT, 0.95);
    let old_x = |n: f64| 10.0 * n / (1.0 + 0.05 * (n - 1.0) + 0.015 * n * (n - 1.0));
    for i in 1..=80 {
        let n = (i % 12 + 2) as f64;
        lim.window(n, old_x(n), true, 10.0);
    }
    let old_peak = lim.fit().unwrap().peak;
    assert!(old_peak < 15.0, "old_peak={old_peak}");

    let new_x = |n: f64| 10.0 * n / (1.0 + 0.02 * (n - 1.0) + 0.0009 * n * (n - 1.0));
    for i in 1..=200 {
        let n = (i % 35 + 5) as f64;
        lim.window(n, new_x(n), true, 10.0);
    }
    let new_peak = lim.fit().unwrap().peak;
    assert!(
        new_peak > 22.0,
        "new_peak should adapt upward, got {new_peak}"
    );
}

#[test]
fn gaussian_bocpd_tracks_large_scale_steps_and_ignores_nonfinite() {
    let mut det = GaussianBocpd::new(0.05, Delta::DEFAULT);
    for i in 0..30 {
        let noise = if i % 2 == 0 { 0.5 } else { -0.5 };
        assert!(!det.push(10_000.0 + noise));
    }
    assert!((det.current_mean() - 10_000.0).abs() < 2.0);
    assert!(!det.push(f64::NAN));
    assert!(!det.push(f64::INFINITY));

    let mut detected_up = false;
    for i in 0..16 {
        let noise = if i % 2 == 0 { 0.5 } else { -0.5 };
        if det.push(10_050.0 + noise) {
            detected_up = true;
            break;
        }
    }
    assert!(detected_up, "GaussianBocpd should detect upward step");

    for i in 0..24 {
        let noise = if i % 2 == 0 { 0.5 } else { -0.5 };
        det.push(10_050.0 + noise);
    }
    let mut detected_down = false;
    for i in 0..16 {
        let noise = if i % 2 == 0 { 0.5 } else { -0.5 };
        if det.push(9_980.0 + noise) {
            detected_down = true;
            break;
        }
    }
    assert!(detected_down, "GaussianBocpd should detect downward step");
    assert!(det.current_variance().is_finite() && det.current_variance() > 0.0);

    det.reset();
    assert_eq!(det.map_run_length(), 0);
}

#[test]
fn change_detector_and_shiryaev_roberts_handle_constant_and_shifted_streams() {
    // ChangeDetector 小样本保护（n < 5 不误报）+ 零方差恒定序列能检测阶跃
    let mut cd = ChangeDetector::new(1.0, Delta::DEFAULT);
    for _ in 0..4 {
        assert!(cd.push(10.0).is_none());
    }
    assert!(cd.push(20.0).is_none()); // n==4 推入后才到 5
    let mut cd2 = ChangeDetector::new(1.0, Delta::DEFAULT);
    for _ in 0..6 {
        assert!(cd2.push(10.0).is_none());
    }
    let ch = cd2.push(20.0).expect("constant segment must detect step");
    assert_eq!(ch.shift, Shift::Up);
    assert!(cd2.push(f64::NAN).is_none());

    // ShiryaevRoberts 双向检测与 sr_step 数值守卫
    let mut sr = ShiryaevRoberts::new(2.0, Delta::DEFAULT);
    for i in 0..20 {
        assert!(
            sr.push(100.0 + if i % 2 == 0 { 0.3 } else { -0.3 })
                .is_none()
        );
    }
    let mut up_change = None;
    for _ in 0..10 {
        if let Some(c) = sr.push(110.0) {
            up_change = Some(c);
            break;
        }
    }
    assert_eq!(up_change.unwrap().shift, Shift::Up);

    for i in 0..20 {
        let _ = sr.push(110.0 + if i % 2 == 0 { 0.3 } else { -0.3 });
    }
    let mut down_change = None;
    for _ in 0..10 {
        if let Some(c) = sr.push(100.0) {
            down_change = Some(c);
            break;
        }
    }
    assert_eq!(down_change.unwrap().shift, Shift::Down);

    let (r_inf, hit) = sr_step(f64::NEG_INFINITY, 1000.0, Delta::DEFAULT);
    assert!(hit && r_inf == f64::NEG_INFINITY);
    let (r_nan, hit_nan) = sr_step(0.0, f64::NAN, Delta::DEFAULT);
    assert!(!hit_nan && r_nan == 0.0);
}

#[test]
fn shrinkage_handles_zero_variance_mixed_variance_and_small_groups() {
    let mut g1 = Moments::default();
    let mut g2 = Moments::default();
    let mut g3 = Moments::default();
    let mut g4 = Moments::default();
    for x in [10.0, 10.0, 10.0] {
        g1.push(x);
    }
    assert!(shrink_normal_prior(&[g1.clone()]).is_none());

    // 全零方差不同均值
    for x in [20.0, 20.0, 20.0] {
        g2.push(x);
    }
    let (mu, tau2) = shrink_normal_prior(&[g1.clone(), g2.clone()]).unwrap();
    assert!((mu - 15.0).abs() < 1e-12);
    assert!(tau2 > 0.0);
    assert!((shrink_normal_mean(mu, tau2, &g1) - 10.0).abs() < 1e-12);

    // 混合零方差与正方差 + James-Stein k < 4 退化 vs k >= 4 收缩
    let js_small = james_stein_means(&[g1.clone(), g2.clone()]);
    assert_eq!(js_small, vec![10.0, 20.0]);

    for x in [11.0, 13.0, 12.0, 14.0] {
        g3.push(x);
    }
    for x in [14.0, 16.0, 15.0, 17.0] {
        g4.push(x);
    }
    let mut g5 = Moments::default();
    for x in [13.0, 15.0] {
        g5.push(x);
    }
    let prior = shrink_normal_prior(&[g1.clone(), g3.clone(), g4.clone(), g5.clone()]).unwrap();
    assert!(prior.0.is_finite() && prior.1.is_finite() && prior.1 >= 0.0);

    let js = james_stein_means(&[g1, g2, g3, g4, g5, Moments::default()]);
    assert_eq!(js.len(), 6);
    assert!(js.iter().all(|v| v.is_finite()));
    assert_eq!(js[5], 0.0);
}

#[test]
fn shrink_normal_prior_mixed_zero_and_noisy_preserves_tau2_and_js_infinity() {
    let mut g_zero = Moments::default();
    for x in [10.0, 10.0] {
        g_zero.push(x);
    }
    let mut g_noisy_1 = Moments::default();
    for x in [19.0, 21.0] {
        g_noisy_1.push(x);
    }
    // Challenger reproducer 1: 1 zero-variance + 1 noisy(v=1.0) -> exact analytical limit tau2 = 49.5
    let (mu, tau2) = shrink_normal_prior(&[g_zero.clone(), g_noisy_1.clone()]).unwrap();
    assert!(
        tau2 > 40.0 && (tau2 - 49.5).abs() < 1e-9,
        "mu={mu}, tau2={tau2}"
    );
    assert!(mu > 10.0 && mu < 20.0, "mu={mu}");

    // Challenger reproducer 2: 1 zero-variance + 3 noisy groups
    let mut g_noisy_2 = Moments::default();
    for x in [29.0, 31.0] {
        g_noisy_2.push(x);
    }
    let mut g_noisy_3 = Moments::default();
    for x in [39.0, 41.0] {
        g_noisy_3.push(x);
    }
    let (mu4, tau2_4) =
        shrink_normal_prior(&[g_zero.clone(), g_noisy_1, g_noisy_2, g_noisy_3]).unwrap();
    assert!(tau2_4 > 200.0, "mu4={mu4}, tau2_4={tau2_4}");
    assert!(mu4 > 15.0 && mu4.is_finite(), "mu4={mu4}");

    // Two distinct zero-variance groups + noisy group
    let mut g_zero_b = Moments::default();
    for x in [20.0, 20.0] {
        g_zero_b.push(x);
    }
    let mut g_mid = Moments::default();
    for x in [14.0, 16.0] {
        g_mid.push(x);
    }
    let (mu_2z, tau2_2z) = shrink_normal_prior(&[g_zero, g_zero_b, g_mid]).unwrap();
    assert!((mu_2z - 15.0).abs() < 1e-9, "mu_2z={mu_2z}");
    assert!((tau2_2z - 50.0).abs() < 1e-6, "tau2_2z={tau2_2z}");

    // James-Stein with huge between-group dispersion (S = inf) must not collapse to mu_hat
    let mut big_groups = Vec::new();
    for base in [1e160, 2e160, 3e160, 4e160] {
        let mut g = Moments::default();
        g.push(base);
        g.push(base);
        big_groups.push(g);
    }
    let mut g_small_var = Moments::default();
    g_small_var.push(0.0);
    g_small_var.push(2.0);
    big_groups.push(g_small_var);
    let js_big = james_stein_means(&big_groups);
    assert!((js_big[0] - 1e160).abs() / 1e160 < 1e-12);
    assert!((js_big[3] - 4e160).abs() / 4e160 < 1e-12);
}

#[test]
fn gaussian_bocpd_new_adapts_to_small_scales_and_ignores_stationary_noise() {
    // 1e-9 -> 1e-6 -> 1e-3
    let mut det = GaussianBocpd::new(0.05, Delta::DEFAULT);
    for _ in 0..40 {
        assert!(!det.push(1e-9));
    }
    let mut detected_1 = false;
    for _ in 0..20 {
        if det.push(1e-6) {
            detected_1 = true;
            break;
        }
    }
    assert!(
        detected_1,
        "GaussianBocpd::new must detect 1e-9 -> 1e-6 shift"
    );

    for _ in 0..30 {
        det.push(1e-6);
    }
    let mut detected_2 = false;
    for _ in 0..20 {
        if det.push(1e-3) {
            detected_2 = true;
            break;
        }
    }
    assert!(
        detected_2,
        "GaussianBocpd::new must track post-reset scale 1e-6 -> 1e-3"
    );

    // 1e-4 -> 1e-2
    let mut det_milli = GaussianBocpd::new(0.05, Delta::DEFAULT);
    for _ in 0..40 {
        assert!(!det_milli.push(1e-4));
    }
    let mut detected_milli = false;
    for _ in 0..20 {
        if det_milli.push(1e-2) {
            detected_milli = true;
            break;
        }
    }
    assert!(
        detected_milli,
        "GaussianBocpd::new must detect 1e-4 -> 1e-2 shift"
    );

    // 0.0 -> 1e-6
    let mut det_zero = GaussianBocpd::new(0.05, Delta::DEFAULT);
    for _ in 0..40 {
        assert!(!det_zero.push(0.0));
    }
    let mut detected_zero = false;
    for _ in 0..20 {
        if det_zero.push(1e-6) {
            detected_zero = true;
            break;
        }
    }
    assert!(
        detected_zero,
        "GaussianBocpd::new must detect 0.0 -> 1e-6 shift"
    );

    // 10.0 -> 20.0 and 1e9 -> 2e9
    for (a, b) in [(10.0, 20.0), (1e9, 2e9)] {
        let mut d = GaussianBocpd::new(0.05, Delta::DEFAULT);
        for _ in 0..40 {
            assert!(!d.push(a));
        }
        let mut hit = false;
        for _ in 0..20 {
            if d.push(b) {
                hit = true;
                break;
            }
        }
        assert!(hit, "GaussianBocpd::new must detect {a} -> {b}");
    }

    // Stationary N(0, 1) and N(10, 1) and zero-inflated noisy stream: zero false alarms
    let mut rng = crate::rng::Rng::seed(42);
    let mut det_n0 = GaussianBocpd::new(0.05, Delta::DEFAULT);
    let mut det_n10 = GaussianBocpd::new(0.05, Delta::DEFAULT);
    for _ in 0..200 {
        let z = rng.normal();
        assert!(!det_n0.push(z), "false alarm on stationary N(0, 1)");
        assert!(
            !det_n10.push(10.0 + z),
            "false alarm on stationary N(10, 1)"
        );
    }

    let mut det_quant = GaussianBocpd::new(0.05, Delta::DEFAULT);
    for i in 0..100 {
        let v = match i % 4 {
            0 | 2 => 0.0,
            1 => 1.0,
            _ => -1.0,
        };
        assert!(
            !det_quant.push(v),
            "false alarm on stationary quantized stream at step {i}"
        );
    }

    // Gradual drift stays finite without NaN/Inf
    let mut det_drift = GaussianBocpd::new(0.05, Delta::DEFAULT);
    for i in 0..80 {
        let _ = det_drift.push(1e-6 + (i as f64) * 1e-5);
        assert!(det_drift.current_mean().is_finite());
        assert!(det_drift.current_variance().is_finite());
    }

    // with_prior preserves exact caller-specified prior
    let mut det_prior = GaussianBocpd::with_prior(0.05, Delta::DEFAULT, 100.0, 0.5, 2.0, 4.0);
    assert!((det_prior.current_mean() - 100.0).abs() < 1e-12);
    det_prior.push(100.0);
    assert!(det_prior.current_mean().is_finite());
}

#[test]
fn usl_decode_rejects_mismatched_regression_dims() {
    use crate::regress::RegressionSums;

    let mut bad_sums = RegressionSums::new(1);
    for _ in 0..10 {
        bad_sums.push(&[1.0], 1.0);
    }
    let mut w = Writer::new();
    bad_sums.encode(&mut w);
    w.f64(0.0);
    w.f64(1.0);
    w.f64(10.0);
    assert_eq!(
        Usl::decode(&mut Reader::new(w.as_slice())),
        Err(DecodeError::Invalid("usl dims"))
    );

    let mut bad_sums2 = RegressionSums::new(2);
    bad_sums2.push(&[1.0, 2.0], 1.0);
    let mut w2 = Writer::new();
    bad_sums2.encode(&mut w2);
    assert_eq!(
        Usl::decode(&mut Reader::new(w2.as_slice())),
        Err(DecodeError::Invalid("usl dims"))
    );

    // Default empty Usl (dims == 0, count == 0) still decodes cleanly
    let mut w_empty = Writer::new();
    Usl::default().encode(&mut w_empty);
    let decoded_empty = Usl::decode(&mut Reader::new(w_empty.as_slice())).unwrap();
    assert!(decoded_empty.fit(Delta::DEFAULT).is_none());
}
