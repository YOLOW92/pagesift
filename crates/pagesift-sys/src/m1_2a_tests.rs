#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout};
use std::sync::{Arc, Barrier};

use crate::{SmallCache, trim_memory};

#[test]
fn small_cache_treiber_pools_handle_concurrent_alloc_dealloc_and_realloc() {
    const THREADS: usize = 8;
    const ITERS: usize = 400;
    let barrier = Arc::new(Barrier::new(THREADS));
    let mut handles = Vec::with_capacity(THREADS);

    for tid in 0..THREADS {
        let b = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            b.wait();
            let mut ptrs: Vec<(*mut u8, Layout)> = Vec::new();
            for i in 0..ITERS {
                let sz = match (tid + i) % 5 {
                    0 => 16,
                    1 => 48,
                    2 => 128,
                    3 => 256,
                    _ => 512,
                };
                let layout = Layout::from_size_align(sz, 16).unwrap();
                // SAFETY: layout 非零且对齐为 2 的幂 <= 16。
                let p = unsafe { SmallCache.alloc_zeroed(layout) };
                assert!(!p.is_null());
                assert_eq!((p as usize) % 16, 0);
                // SAFETY: p 刚按 layout 分配且清零。
                unsafe {
                    let slice = std::slice::from_raw_parts_mut(p, sz);
                    assert!(slice.iter().all(|&b| b == 0));
                    slice.fill((tid as u8).wrapping_add(i as u8));
                }
                if i % 3 == 0 {
                    let new_sz = if sz < 512 { sz + 64 } else { 1024 };
                    let new_layout = Layout::from_size_align(new_sz, 16).unwrap();
                    // SAFETY: p 归属 SmallCache 且 new_sz > 0。
                    let q = unsafe { SmallCache.realloc(p, layout, new_sz) };
                    assert!(!q.is_null());
                    ptrs.push((q, new_layout));
                } else {
                    ptrs.push((p, layout));
                }
                if ptrs.len() > 40 {
                    let (old_p, old_l) = ptrs.remove(0);
                    // SAFETY: old_p 由 SmallCache 分配且未释放。
                    unsafe { SmallCache.dealloc(old_p, old_l) };
                }
            }
            for (p, l) in ptrs {
                // SAFETY: p 尚未释放。
                unsafe { SmallCache.dealloc(p, l) };
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }
    trim_memory();
}

#[test]
fn drain_global_pools_reclaims_only_fully_returned_chunks() {
    // 先清理历史池残留
    let _ = SmallCache::drain_global_pools();

    // 512B 档每 64 KiB 大块含 127 个小块；在子线程内连续申请 128 块确保至少生成 1 个独占整块
    let layout = Layout::from_size_align(512, 16).unwrap();
    let held_ptr_usize: usize = std::thread::spawn(move || {
        let mut list = Vec::with_capacity(128);
        for _ in 0..128 {
            // SAFETY: layout 有效。
            let p = unsafe { SmallCache.alloc(layout) };
            assert!(!p.is_null());
            list.push(p);
        }
        // 留出第 0 块暂不释放，其余全部归还；线程退出时 TLS Cache 冲刷入全局 POOLS
        let held = list.remove(0);
        for p in list {
            // SAFETY: p 有效。
            unsafe { SmallCache.dealloc(p, layout) };
        }
        held as usize
    })
    .join()
    .unwrap();

    // 第一个块仍被 held_ptr 占用 1 槽，只有全空块能被回收（若多出整块则回收，held 所在块必保留）
    let _ = SmallCache::drain_global_pools();

    // 现在释放 held_ptr，再 drain 应把剩余整个 64 KiB 块归还系统
    let held_ptr = held_ptr_usize as *mut u8;
    // SAFETY: held_ptr 之前保留未释放。
    unsafe { SmallCache.dealloc(held_ptr, layout) };
    let reclaimed = SmallCache::drain_global_pools();
    assert!(
        reclaimed >= 64 * 1024,
        "expected >= 64 KiB reclaimed after final block freed, got {reclaimed}"
    );
    // 再次 drain 幂等返回 0
    assert_eq!(SmallCache::drain_global_pools(), 0);
}
