use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use pagesift_stat::Delta;
use reqwest::header::{CONTENT_ENCODING, HeaderMap, HeaderValue};

use crate::client::decode_body;
use crate::offload::{effective_zstd_threads, in_cpu_worker, on_cpu, set_in_worker_probe};
use crate::resources::{
    ExecutionBudget, MemoryPressure, MemoryPsi, active_budget, apply_pressure_and_hooks,
    clear_execution_budget, effective_cpu_threads, read_memory, register_pressure_hook,
    set_execution_budget, update_pressure,
};
use crate::simd::{
    MultiByteProfile, count_high_bytes_capped, find_byte, find_subslice, is_ascii,
    scan_multibyte_profile,
};
use crate::wait::LatencyShiftDetector;

static GLOBAL_BUDGET_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn scalar_multibyte_profile(sample: &[u8]) -> MultiByteProfile {
    let mut prof = MultiByteProfile::default();
    let chunks = sample.len() / 4;
    for c in 0..chunks {
        let base = c * 4;
        let (b0, b1, b2, b3) = (
            sample[base],
            sample[base + 1],
            sample[base + 2],
            sample[base + 3],
        );
        if b2 == 0 && b3 == 0 && (b0 != 0 || b1 != 0) {
            prof.le32 += 1;
        } else if b0 == 0 && b1 == 0 && (b2 != 0 || b3 != 0) {
            prof.be32 += 1;
        }
    }
    let pairs = sample.len() / 2;
    for p in 0..pairs {
        let b0 = sample[p * 2];
        let b1 = sample[p * 2 + 1];
        if b0 == 0 {
            prof.even_zeros += 1;
        } else {
            prof.even_non_zeros += 1;
        }
        if b1 == 0 {
            prof.odd_zeros += 1;
        } else {
            prof.odd_non_zeros += 1;
        }
        if matches!(b0, 0x20 | 0x0A | 0x0D | 0x09) && b1 == 0 {
            prof.le_delims += 1;
        } else if b0 == 0 && matches!(b1, 0x20 | 0x0A | 0x0D | 0x09) {
            prof.be_delims += 1;
        }
    }
    prof
}

#[test]
fn simd_primitives_match_scalar_across_all_boundaries_and_odd_lengths() {
    for len in 0..=128 {
        let base: Vec<u8> = (0..len).map(|i| ((i * 7 + 1) % 127) as u8).collect();
        assert!(is_ascii(&base));
        assert_eq!(count_high_bytes_capped(&base, 8), 0);
        assert_eq!(find_byte(&base, 0xFF), None);

        for pos in 0..len {
            let mut with_needle = base.clone();
            with_needle[pos] = b'<';
            assert_eq!(
                find_byte(&with_needle, b'<'),
                with_needle.iter().position(|&b| b == b'<'),
                "len={len} pos={pos}"
            );

            let mut with_high = base.clone();
            with_high[pos] = 0x80 | (pos as u8);
            assert!(!is_ascii(&with_high), "len={len} pos={pos}");
            let expected_hi = with_high.iter().filter(|&&b| b >= 0x80).take(8).count();
            assert_eq!(count_high_bytes_capped(&with_high, 8), expected_hi);
        }
    }

    // find_subslice 含空串、单字节、重叠匹配与多边界
    assert_eq!(find_subslice(b"", b""), Some(0));
    assert_eq!(find_subslice(b"", b"a"), None);
    assert_eq!(find_subslice(b"abc", b"abcd"), None);
    let hay = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaababc";
    assert_eq!(find_subslice(hay, b"ababc"), Some(32));
    assert_eq!(find_subslice(hay, b"-->"), None);

    // scan_multibyte_profile 与 3 遍标量循环在长度 0..=128（含奇数、UTF-16/32、分隔符）下逐字段等价
    for len in 0..=128 {
        let mut buf = vec![0u8; len];
        for (i, b) in buf.iter_mut().enumerate() {
            *b = match i % 7 {
                0 => 0,
                1 => 0x20,
                2 => 0x0A,
                3 => 0x41,
                4 => 0,
                5 => 0x09,
                _ => 0xE4,
            };
        }
        assert_eq!(
            scan_multibyte_profile(&buf),
            scalar_multibyte_profile(&buf),
            "multibyte profile mismatch at len={len}"
        );
    }
}

#[test]
fn execution_budget_clamps_memory_and_threads_with_pressure_hysteresis() {
    // 滞回状态机单元测试（纯函数确定性覆盖全部升降档边界）
    let mut p = MemoryPressure::Normal;
    p = update_pressure(p, 0.30, 1024, None);
    assert_eq!(p, MemoryPressure::Normal);

    p = update_pressure(p, 0.21, 1024, None);
    assert_eq!(p, MemoryPressure::Elevated);
    // 滞回防抖：0.25 未达 0.28 退出门槛，保持 Elevated
    p = update_pressure(p, 0.25, 1024, None);
    assert_eq!(p, MemoryPressure::Elevated);
    p = update_pressure(p, 0.29, 1024, None);
    assert_eq!(p, MemoryPressure::Normal);

    // PSI 驱动进入 High 与 Critical
    p = update_pressure(
        p,
        0.50,
        1024,
        Some(MemoryPsi {
            some_avg10: 42.0,
            full_avg10: 2.0,
        }),
    );
    assert_eq!(p, MemoryPressure::High);
    p = update_pressure(
        p,
        0.50,
        1024,
        Some(MemoryPsi {
            some_avg10: 42.0,
            full_avg10: 26.0,
        }),
    );
    assert_eq!(p, MemoryPressure::Critical);
    // Critical 退出滞回：full=11 < 12 且 avail_ratio=0.08 < 0.10 -> 仍留 Critical
    p = update_pressure(
        p,
        0.08,
        1024,
        Some(MemoryPsi {
            some_avg10: 5.0,
            full_avg10: 11.0,
        }),
    );
    assert_eq!(p, MemoryPressure::Critical);
    // 恢复至满足退出门槛后逐级回落
    p = update_pressure(
        p,
        0.15,
        1024,
        Some(MemoryPsi {
            some_avg10: 5.0,
            full_avg10: 2.0,
        }),
    );
    assert_eq!(p, MemoryPressure::High);

    let b = ExecutionBudget::cpu_only(8, 32 * 1024 * 1024, Some(150));
    assert_eq!(b.effective_cpu_threads(MemoryPressure::Normal), 8);
    assert_eq!(b.effective_cpu_threads(MemoryPressure::Elevated), 6);
    assert_eq!(b.effective_cpu_threads(MemoryPressure::High), 4);
    assert_eq!(b.effective_cpu_threads(MemoryPressure::Critical), 1);
    // wall-clock: only an arbitrary Instant base for pure Duration arithmetic; never waits or measures elapsed time
    let t0 = Instant::now();
    assert!(b.deadline_from(t0).unwrap() > t0);

    // 全局原子预算对 read_memory 与 decode_body 的强制夹紧
    let _guard = GLOBAL_BUDGET_TEST_LOCK.blocking_lock();
    struct ResetBudget;
    impl Drop for ResetBudget {
        fn drop(&mut self) {
            clear_execution_budget();
        }
    }
    let _reset = ResetBudget;

    set_execution_budget(ExecutionBudget {
        max_cpu_threads: 2,
        memory_cap_bytes: 32 * 1024 * 1024,
        gpu_vram_cap_bytes: 0,
        deadline_ms: Some(500),
    });
    assert_eq!(active_budget().max_cpu_threads, 2);
    assert_eq!(effective_cpu_threads(16), 2);
    if let Some(snap) = read_memory() {
        assert!(snap.total_bytes <= 32 * 1024 * 1024);
        assert!(snap.available_bytes <= 32 * 1024 * 1024);
    }

    // 注册钩子与 Critical 触发验证（不改写全局 BODY_CAP，避免并发 HTTP 测试误截断）
    static HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);
    fn on_pressure(_p: MemoryPressure) {
        HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    register_pressure_hook(on_pressure);
    let next_p = apply_pressure_and_hooks(1024, 0, 0.02, None);
    assert_eq!(next_p, MemoryPressure::Critical);
    assert_eq!(effective_zstd_threads(), 1);
    assert!(HOOK_CALLS.load(Ordering::Relaxed) >= 1);
    clear_execution_budget();

    // decode_body 受 active_budget().memory_cap_bytes 夹紧（使用 64 KiB 上限，保持并发响应安全）
    set_execution_budget(ExecutionBudget::cpu_only(2, 64 * 1024, None));
    let raw = pagesift_compress::compress(&vec![b'x'; 128 * 1024], 3);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_ENCODING, HeaderValue::from_static("zstd"));
    let decoded = decode_body(&mut headers, raw, 256 * 1024, false).unwrap();
    assert!(decoded.body.len() <= 64 * 1024);
    assert!(decoded.truncated);
}

#[tokio::test]
async fn offload_respects_worker_probe_and_budget_guard() {
    let _guard = GLOBAL_BUDGET_TEST_LOCK.lock().await;
    struct ResetBudget;
    impl Drop for ResetBudget {
        fn drop(&mut self) {
            clear_execution_budget();
        }
    }
    let _reset = ResetBudget;

    set_in_worker_probe(|| false);
    assert!(!in_cpu_worker());
    set_execution_budget(ExecutionBudget::cpu_only(1, 1024 * 1024, None));
    assert_eq!(effective_zstd_threads(), 1);
    let v = on_cpu(128 * 1024, || 42usize).await;
    assert_eq!(v, 42);
}

#[test]
fn latency_shift_detector_ignores_jitter_and_detects_regime_step() {
    let mut det = LatencyShiftDetector::new(Delta::DEFAULT);
    assert!(!det.push(f64::NAN));
    assert!(!det.push(-1.0));

    // 平稳重尾抖动（20ms +/- 5ms）不应误重置
    for i in 0..80 {
        let ms = if i % 2 == 0 { 0.015 } else { 0.025 };
        assert!(!det.push(ms));
    }
    // 持续跳变到 400ms 应在数个样本内触发重置
    let mut triggered = false;
    for _ in 0..20 {
        if det.push(0.400) {
            triggered = true;
            break;
        }
    }
    assert!(
        triggered,
        "LatencyShiftDetector should detect 20ms -> 400ms shift"
    );
}
