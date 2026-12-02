use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use pagesift_policy::{RateLimitConfig, RateLimiter};

use crate::admit::{Admission, ExecutionBudget, MemoryPressure, Snapshot};
use crate::cpu::Pool;
use crate::ring::{BoundedRing, InlineJob};
use crate::sniff::{has_client_redirect, has_script_tag};

struct DropCounter(Arc<AtomicUsize>);
impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn inline_job_runs_and_drops_inline_and_oversized_without_double_drop() {
    // 1. 内联（<= 112B）未执行直接丢弃：精确析构 1 次
    let drops = Arc::new(AtomicUsize::new(0));
    {
        let dc = DropCounter(Arc::clone(&drops));
        let _job = InlineJob::new(move || drop(dc));
    }
    assert_eq!(drops.load(Ordering::SeqCst), 1);

    // 2. 超大（> 112B）回退 Box，执行 & 未执行均精确析构 1 次
    let drops_big = Arc::new(AtomicUsize::new(0));
    {
        let dc = DropCounter(Arc::clone(&drops_big));
        let pad = [7u8; 256];
        let _job = InlineJob::new(move || {
            let _ = pad[0];
            drop(dc);
        });
    }
    assert_eq!(drops_big.load(Ordering::SeqCst), 1);

    // 3. 执行期间 panic（内联与 Box 两种路径）：ManuallyDrop 保证绝不二次析构
    let drops_panic = Arc::new(AtomicUsize::new(0));
    let dc = DropCounter(Arc::clone(&drops_panic));
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let job = InlineJob::new(move || {
            let _keep = dc;
            panic!("inline boom");
        });
        job.run();
    }));
    assert!(res.is_err());
    assert_eq!(drops_panic.load(Ordering::SeqCst), 1);

    let drops_big_panic = Arc::new(AtomicUsize::new(0));
    let dc2 = DropCounter(Arc::clone(&drops_big_panic));
    let pad = [9u8; 256];
    let res2 = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let job = InlineJob::new(move || {
            let _keep = (dc2, pad);
            panic!("boxed boom");
        });
        job.run();
    }));
    assert!(res2.is_err());
    assert_eq!(drops_big_panic.load(Ordering::SeqCst), 1);
}

#[test]
fn bounded_ring_mpmc_stress_preserves_every_item() {
    let ring = BoundedRing::new(4);
    for i in 0..4 {
        assert!(ring.try_push(i).is_ok());
    }
    assert_eq!(ring.try_push(99), Err(99));
    for i in 0..4 {
        assert_eq!(ring.try_pop(), Some(i));
    }
    assert_eq!(ring.try_pop(), None);

    const PRODUCERS: usize = 4;
    const CONSUMERS: usize = 4;
    const PER_PRODUCER: usize = 2_000;
    let mpmc = Arc::new(BoundedRing::<usize>::new(64));
    let consumed_sum = Arc::new(AtomicUsize::new(0));
    let consumed_count = Arc::new(AtomicUsize::new(0));
    let producers_done = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::new();
    for p in 0..PRODUCERS {
        let r = Arc::clone(&mpmc);
        let done = Arc::clone(&producers_done);
        handles.push(std::thread::spawn(move || {
            for k in 0..PER_PRODUCER {
                let mut val = p * PER_PRODUCER + k + 1;
                while let Err(v) = r.try_push(val) {
                    val = v;
                    std::thread::yield_now();
                }
            }
            done.fetch_add(1, Ordering::Release);
        }));
    }
    for _ in 0..CONSUMERS {
        let r = Arc::clone(&mpmc);
        let sum = Arc::clone(&consumed_sum);
        let cnt = Arc::clone(&consumed_count);
        let done = Arc::clone(&producers_done);
        handles.push(std::thread::spawn(move || {
            loop {
                if let Some(v) = r.try_pop() {
                    sum.fetch_add(v, Ordering::Relaxed);
                    cnt.fetch_add(1, Ordering::Relaxed);
                } else if done.load(Ordering::Acquire) == PRODUCERS {
                    while let Some(v) = r.try_pop() {
                        sum.fetch_add(v, Ordering::Relaxed);
                        cnt.fetch_add(1, Ordering::Relaxed);
                    }
                    break;
                } else {
                    std::thread::yield_now();
                }
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let total_items = PRODUCERS * PER_PRODUCER;
    let expected_sum = total_items * (total_items + 1) / 2;
    assert_eq!(consumed_count.load(Ordering::SeqCst), total_items);
    assert_eq!(consumed_sum.load(Ordering::SeqCst), expected_sum);
}

#[tokio::test]
async fn pool_in_worker_effective_workers_and_oversized_jobs() {
    assert!(!Pool::in_worker());
    let pool = Pool::new(4).unwrap();
    let inside = pool.run(Some(7), Pool::in_worker).await.unwrap();
    assert!(inside);

    // 超大闭包 > 112B 正常执行并返回结果
    let big = [42u8; 256];
    let sum = pool
        .run(None, move || big.iter().map(|&b| b as usize).sum::<usize>())
        .await
        .unwrap();
    assert_eq!(sum, 256 * 42);

    // 动态缩放有效工人数
    pool.set_effective_workers(2);
    assert!(pool.effective_workers() <= 2);
    assert!(pool.capacity() <= 4);
    pool.set_effective_workers(4);
    assert_eq!(pool.active(), 0);
}

#[tokio::test]
async fn admission_compute_and_gpu_permits_prevent_oversubscription() {
    let adm = Arc::new(Admission::with_cpu_capacity(4, 4));
    let budget = ExecutionBudget {
        max_cpu_threads: 4,
        memory_cap_bytes: usize::MAX,
        gpu_vram_cap_bytes: 1024,
        deadline_ms: None,
    };

    // ComputePermit 防超卖
    let p1 = adm.try_acquire_compute(3, &budget).unwrap();
    assert_eq!(p1.reserved_threads(), 3);
    assert_eq!(adm.effective_cpu_workers(&budget), 1);
    assert!(adm.try_acquire_compute(2, &budget).is_none());

    let adm2 = Arc::clone(&adm);
    let waiter = tokio::spawn(async move { adm2.acquire_compute(2, &budget).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(p1);
    let p2 = waiter.await.unwrap();
    assert_eq!(p2.reserved_threads(), 2);
    drop(p2);

    // GpuPermit：gpu_vram_cap_bytes == 0 时强制返回 None（R4 禁本机 GPU 约束）
    let no_gpu = ExecutionBudget::cpu_only(4, usize::MAX, None);
    assert!(adm.try_acquire_gpu(128, &no_gpu).is_none());
    assert!(adm.acquire_gpu(128, &no_gpu).await.is_none());

    // GPU 配额与超限防超卖
    assert!(adm.try_acquire_gpu(2048, &budget).is_none());
    let g1 = adm.try_acquire_gpu(600, &budget).unwrap();
    assert_eq!(g1.reserved_vram_bytes(), 600);
    assert!(adm.try_acquire_gpu(600, &budget).is_none());

    let adm3 = Arc::clone(&adm);
    let g_waiter = tokio::spawn(async move { adm3.acquire_gpu(600, &budget).await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    drop(g1);
    let g2 = g_waiter.await.unwrap().unwrap();
    drop(g2);

    adm.note_gpu_stats(3);
    let net = RateLimiter::new(RateLimitConfig::default());
    let snap = adm.snapshot_with_budget(&net, None, &budget);
    assert_eq!(snap.gpu_vram_limit_bytes, 1024);
    assert_eq!(snap.gpu_oom_splits, 3);
    assert!(snap.gpu_shadow_price().is_finite());

    let snap_no_gpu = Snapshot {
        gpu_vram_limit_bytes: 0,
        memory_pressure: MemoryPressure::Critical,
        ..snap
    };
    assert_eq!(snap_no_gpu.gpu_shadow_price(), f64::INFINITY);
    assert_eq!(
        snap_no_gpu
            .prices()
            .get(pagesift_stat::decide::Resource::Memory),
        f64::INFINITY
    );
}

#[test]
fn sniff_matches_naive_windows_across_boundaries() {
    fn naive_script(html: &str) -> bool {
        html.as_bytes()
            .windows(7)
            .any(|w| w.eq_ignore_ascii_case(b"<script"))
    }
    fn naive_redirect(html: &str) -> bool {
        [
            b"location.href".as_slice(),
            b"location.replace".as_slice(),
            b"location.assign".as_slice(),
            b"window.location".as_slice(),
        ]
        .iter()
        .any(|p| {
            html.as_bytes()
                .windows(p.len())
                .any(|w| w.eq_ignore_ascii_case(p))
        })
    }

    let cases = [
        "",
        "<scrip",
        "<ScRiPt>",
        "location.foo",
        "mywindow.location",
        "Location.Href='x'",
        "LOCATION.REPLACE('x')",
        "location.Assign('x')",
        "Window.Location='x'",
    ];
    for pad_len in [0usize, 14, 15, 16, 30, 31, 32, 63, 64] {
        for pat in cases {
            let mut s = "a".repeat(pad_len);
            s.push_str(pat);
            s.push_str("tail");
            assert_eq!(
                has_script_tag(&s),
                naive_script(&s),
                "pad={pad_len} pat={pat}"
            );
            assert_eq!(
                has_client_redirect(&s),
                naive_redirect(&s),
                "pad={pad_len} pat={pat}"
            );
        }
    }
}
