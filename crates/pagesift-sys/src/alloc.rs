//! 小块内存的分配缓存（全局分配器 [`SmallCache`]）。
//!
//! 剖析（callgrind）里 PDF 转换约一成、xlsx 约 6% 的指令在 glibc 的 malloc/free 里：几十万个
//! 几十字节的小对象一个个分配、释放。192 vCPU 双路机器上真实网页的正文抽取过了 32 线程反而
//! 变慢，工作集是 DOM 和字符串分配，也是卡在分配器上（`docs/history/0.70_p4_step4_2_e1.md`）。
//! 这里按"顺应计算机"的办法接管 512 字节以内、对齐不超过 16 字节的分配：
//!
//! - 16 档大小（16、32 … 512 字节），尺寸到档位查表，没有分支；
//! - 每个线程每档一条空闲链表（空闲块的头 8 字节存下一块），后进先出：刚释放的块马上被复用，
//!   它还在 CPU 缓存里；分配、释放都不加锁、不碰原子变量；
//! - 链表空了从系统要一块 64 KB 的连续内存，按需从前往后一块块切（同一档的对象挨在一起，
//!   顺着地址走）；没切到的部分不碰，不占缓存也不占物理页；
//! - 线程缓存和全局池之间整批搬（一批 32 块串成一条链），全局池里存的是"批"的链表，
//!   锁里只摘、挂一个指针，不在锁里走链表；
//! - 全局池按 NUMA 节点分片：线程只和自己所在节点的池打交道。192 vCPU 那轮的教训是跨节点
//!   共享的东西会让缓存行在两个 Socket 之间来回搬，局部性优先（`0.70_p1_cpu_scaling_usl.md`）；
//!   分片按节点而不按 CPU，线程在节点内怎么迁移都不影响（`0.70_p2_step2_numa_executor.md`
//!   证伪了逐逻辑 CPU 绑定）。块在哪个节点释放就留在哪个节点：同一轮还证实远端首次分配不是
//!   主因，不值得为每次释放查块的归属；
//! - 每个线程缓存的总量不超过它分到的那份 L2（L2 大小 ÷ 共用它的逻辑 CPU 数）：超出的块
//!   反正已经不在这个核的缓存里，留在线程里没有好处，还会在 192 个线程时把固定开销堆大
//!   （`0.70_p4_memory_envelope.md`）。每档的上限从一批起步，向全局池要一次涨一批：只在
//!   线程真的反复要这一档时才多留；
//! - 线程退出时缓存整体还给全局池。
//!
//! 更大的、对齐要求更高的照旧交给系统分配器（大块还受 [`crate::tune_allocator`] 的 mmap 阈值
//! 管着，用完马上还给系统）。全局池中所有小块均出自 `64 KiB` 对齐的 [`ChunkHeader`] 大块，
//! 经无锁双 Treiber 栈按批流转，在内存严重承压时可通过 [`SmallCache::drain_global_pools`] 整块归还系统。

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, UnsafeCell};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// 各档的块大小。都是 16 的倍数：从 64 字节对齐的大块切出来，每块都 16 字节对齐。
const SIZES: [usize; 16] = [
    16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512,
];
const CLASSES: usize = SIZES.len();
const MAX_SMALL: usize = 512;
const MAX_ALIGN: usize = 16;
/// 向系统要的大块。
const CHUNK: usize = 64 * 1024;
/// 线程缓存和全局池之间一次搬多少块。
const BATCH: usize = 32;
/// 全局池的分片数，节点号对它取模。只是容量：单节点机器只用第 0 片，没碰过的分片不占物理内存。
const SHARDS: usize = 64;
/// CPU 号到分片的表能登记的 CPU 数，更大的 CPU 号归第 0 片。
const MAX_CPUS: usize = 4096;
/// [协议] 固定魔数 "PSCHUNK1"，用于校验 64 KiB 块头完整性
const CHUNK_MAGIC: u64 = 0x5053_4348_554E_4B31;
/// [协议] 块头占用 1 条 64B 缓存行，保证后续首个小块至少 64B 对齐（>= MAX_ALIGN 16B）
const CHUNK_HEADER_BYTES: usize = 64;
/// [策略] 每分片每档无锁批槽位上限 1024（每批 32 块，单分片单档可无锁缓存 32,768 块）
const POOL_SLOTS: usize = 1024;
/// [策略] 冷溢出锁自旋阈值
const OVERFLOW_SPINS: u32 = 64;

/// `(size + 15) / 16` → 档位。
const CLASS_OF: [u8; MAX_SMALL / 16 + 1] = {
    let mut t = [0u8; MAX_SMALL / 16 + 1];
    let mut i = 0;
    while i < t.len() {
        let size = if i == 0 { 1 } else { i * 16 };
        let mut c = 0;
        while SIZES[c] < size {
            c += 1;
        }
        t[i] = c as u8;
        i += 1;
    }
    t
};

/// 这次分配归不归缓存管，归的话是哪一档。
#[inline]
fn class(layout: Layout) -> Option<usize> {
    (layout.size() <= MAX_SMALL && layout.align() <= MAX_ALIGN)
        .then(|| usize::from(CLASS_OF[layout.size().div_ceil(16)]))
}

/// 空闲块：头 8 字节存链上的下一块；冷溢出路径再用接下来 8 字节存池里的下一批
/// （最小的块 16 字节，放得下）。
struct Node {
    next: *mut Node,
    next_batch: *mut Node,
}

/// 每个 `64 KiB` 对齐大块头部的元数据（占据首条 64B 缓存行）。
#[repr(C, align(64))]
struct ChunkHeader {
    magic: u64,
    drain_head: *mut Node,
    next_touched: *mut ChunkHeader,
    total_blocks: u16,
    drain_count: u16,
    class: u8,
    home_shard: u8,
}

const _: () = assert!(size_of::<ChunkHeader>() == CHUNK_HEADER_BYTES);

#[inline]
#[allow(unsafe_code)]
unsafe fn alloc_chunk(c: usize, home_shard: usize) -> Option<(*mut u8, usize)> {
    // SAFETY: CHUNK 为 64 KiB（2 的幂且非零），满足 Layout 前提。
    let layout = unsafe { Layout::from_size_align_unchecked(CHUNK, CHUNK) };
    // SAFETY: 直接向 System 申请 64 KiB 对齐块，不会重入 SmallCache。
    let chunk = unsafe { System.alloc(layout) };
    if chunk.is_null() {
        return None;
    }
    let size = SIZES[c];
    let total_blocks = (CHUNK - CHUNK_HEADER_BYTES) / size;
    // SAFETY: chunk 刚由 System 分配，长度 CHUNK 且按 CHUNK (64 KiB >= 64) 对齐，独占写入块头并返回首块。
    unsafe {
        chunk.cast::<ChunkHeader>().write(ChunkHeader {
            magic: CHUNK_MAGIC,
            drain_head: ptr::null_mut(),
            next_touched: ptr::null_mut(),
            total_blocks: total_blocks as u16,
            drain_count: 0,
            class: c as u8,
            home_shard: (home_shard % SHARDS) as u8,
        });
        Some((chunk.add(CHUNK_HEADER_BYTES), total_blocks))
    }
}

#[inline]
fn pack(tag: u32, slot_plus_one: u32) -> u64 {
    // [协议] 高 32 位存 ABA 版本号，低 32 位存 1-based 批槽位下标
    ((tag as u64) << 32) | (slot_plus_one as u64)
}

#[inline]
fn unpack(v: u64) -> (u32, u32) {
    // [协议] 拆解 (tag, slot_plus_one)
    ((v >> 32) as u32, v as u32)
}

/// 永久驻留池中的批槽位：不将链表指针侵入用户可分配的 [`Node`] 内存，消除投机读的数据竞争。
struct BatchSlot {
    head: UnsafeCell<*mut Node>,
    next_plus_one: AtomicU32,
}

impl BatchSlot {
    const fn new() -> Self {
        Self {
            head: UnsafeCell::new(ptr::null_mut()),
            next_plus_one: AtomicU32::new(0),
        }
    }
}

/// 全局池一个分片的一档：双无锁版本标签索引 Treiber 栈（`filled_batches` + `free_slots`）+ 冷溢出兜底。
///
/// 每个池按 128 字节对齐，避免相邻硬件预取在各档之间造成伪共享。
#[repr(align(128))]
struct Pool {
    filled_batches: AtomicU64,
    free_slots: AtomicU64,
    bump_slot: AtomicU32,
    overflow_lock: AtomicBool,
    has_overflow: AtomicBool,
    overflow: UnsafeCell<*mut Node>,
    slots: [BatchSlot; POOL_SLOTS],
}

// SAFETY: BatchSlot::head 只在对应 slot_idx 被调用方独占（出栈后到入栈前）时读写；
// overflow 只在持有 overflow_lock 时读写。
#[allow(unsafe_code)]
unsafe impl Sync for Pool {}

impl Pool {
    const fn new() -> Self {
        Pool {
            filled_batches: AtomicU64::new(0),
            free_slots: AtomicU64::new(0),
            bump_slot: AtomicU32::new(0),
            overflow_lock: AtomicBool::new(false),
            has_overflow: AtomicBool::new(false),
            overflow: UnsafeCell::new(ptr::null_mut()),
            slots: [const { BatchSlot::new() }; POOL_SLOTS],
        }
    }

    fn push_stack(&self, stack: &AtomicU64, slot_idx: usize) {
        let slot_plus_one = (slot_idx as u32) + 1;
        let mut cur = stack.load(Ordering::Relaxed);
        loop {
            let (tag, head_plus_one) = unpack(cur);
            self.slots[slot_idx]
                .next_plus_one
                .store(head_plus_one, Ordering::Relaxed);
            let next = pack(tag.wrapping_add(1), slot_plus_one);
            match stack.compare_exchange_weak(cur, next, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => return,
                Err(observed) => cur = observed,
            }
        }
    }

    fn pop_stack(&self, stack: &AtomicU64) -> Option<usize> {
        let mut cur = stack.load(Ordering::Acquire);
        loop {
            let (tag, head_plus_one) = unpack(cur);
            if head_plus_one == 0 {
                return None;
            }
            let slot_idx = (head_plus_one - 1) as usize;
            let next_plus_one = self.slots[slot_idx].next_plus_one.load(Ordering::Relaxed);
            let next = pack(tag.wrapping_add(1), next_plus_one);
            // 成功和失败分支均使用 Acquire，确保重试读取新观察到的槽位时同步于最新推入者的 Release。
            match stack.compare_exchange_weak(cur, next, Ordering::Acquire, Ordering::Acquire) {
                Ok(_) => return Some(slot_idx),
                Err(observed) => cur = observed,
            }
        }
    }

    fn pop_all_slots(&self) -> Option<usize> {
        let mut cur = self.filled_batches.load(Ordering::Acquire);
        loop {
            let (tag, head_plus_one) = unpack(cur);
            if head_plus_one == 0 {
                return None;
            }
            let next = pack(tag.wrapping_add(1), 0);
            match self.filled_batches.compare_exchange_weak(
                cur,
                next,
                Ordering::Acquire,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some((head_plus_one - 1) as usize),
                Err(observed) => cur = observed,
            }
        }
    }

    fn alloc_slot(&self) -> Option<usize> {
        if let Some(slot_idx) = self.pop_stack(&self.free_slots) {
            return Some(slot_idx);
        }
        let mut cur = self.bump_slot.load(Ordering::Relaxed);
        while (cur as usize) < POOL_SLOTS {
            match self.bump_slot.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(cur as usize),
                Err(observed) => cur = observed,
            }
        }
        self.pop_stack(&self.free_slots)
    }

    #[cold]
    fn with_overflow<T>(&self, f: impl FnOnce(&mut *mut Node) -> T) -> T {
        let mut spins = 0u32;
        while self
            .overflow_lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.overflow_lock.load(Ordering::Relaxed) {
                spins = spins.saturating_add(1);
                if spins < OVERFLOW_SPINS {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        }
        // SAFETY: 已取得 overflow_lock，独占访问 self.overflow。
        #[allow(unsafe_code)]
        let r = f(unsafe { &mut *self.overflow.get() });
        self.overflow_lock.store(false, Ordering::Release);
        r
    }

    /// 挂上一条以 null 结尾的链（一批）。
    #[allow(unsafe_code)]
    unsafe fn push(&self, first: *mut Node) {
        if first.is_null() {
            return;
        }
        if let Some(slot_idx) = self.alloc_slot() {
            // SAFETY: slot_idx 由 alloc_slot 独占获得，此时无其他线程持有或读取其 head。
            unsafe { *self.slots[slot_idx].head.get() = first };
            self.push_stack(&self.filled_batches, slot_idx);
            return;
        }
        self.with_overflow(|ov| {
            // SAFETY: first 是调用方独占的空闲块。
            unsafe { (*first).next_batch = *ov };
            *ov = first;
            self.has_overflow.store(true, Ordering::Release);
        });
    }

    /// 摘下一批，池空了返回 null。
    #[allow(unsafe_code)]
    unsafe fn pop(&self) -> *mut Node {
        if let Some(slot_idx) = self.pop_stack(&self.filled_batches) {
            // SAFETY: pop_stack 成功后当前线程独占 slot_idx，且 Acquire 同步于对应 push_stack 的 Release。
            let first = unsafe { *self.slots[slot_idx].head.get() };
            self.push_stack(&self.free_slots, slot_idx);
            return first;
        }
        if !self.has_overflow.load(Ordering::Acquire) {
            return ptr::null_mut();
        }
        self.with_overflow(|ov| {
            let first = *ov;
            if !first.is_null() {
                // SAFETY: 溢出链表中每批第一块存着下一批。
                *ov = unsafe { (*first).next_batch };
                if (*ov).is_null() {
                    self.has_overflow.store(false, Ordering::Release);
                }
            } else {
                self.has_overflow.store(false, Ordering::Release);
            }
            first
        })
    }

    #[allow(unsafe_code)]
    unsafe fn drain_overflow(&self) -> *mut Node {
        if !self.has_overflow.load(Ordering::Acquire) {
            return ptr::null_mut();
        }
        self.with_overflow(|ov| {
            let list = *ov;
            *ov = ptr::null_mut();
            self.has_overflow.store(false, Ordering::Release);
            list
        })
    }
}

static POOLS: [[Pool; CLASSES]; SHARDS] = [const { [const { Pool::new() }; CLASSES] }; SHARDS];

/// 有不止一个节点时为 true；否则不必查当前 CPU。
static MULTI_NODE: AtomicBool = AtomicBool::new(false);
/// CPU 号 → 分片。
static CPU_SHARD: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
/// 每个线程最多缓存多少字节；没探测到 L2 时每档一个大块。
static BUDGET: AtomicUsize = AtomicUsize::new(CLASSES * CHUNK);

/// 当前线程所在节点的分片。只在和全局池打交道时调用（每几十次分配一次）。
fn shard() -> &'static [Pool; CLASSES] {
    &POOLS[current_shard()]
}

fn current_shard() -> usize {
    if !MULTI_NODE.load(Ordering::Relaxed) {
        return 0;
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: 无参数；glibc 走 rseq/vDSO，不进内核。
        #[allow(unsafe_code)]
        let cpu = unsafe { libc::sched_getcpu() };
        if let Ok(cpu) = usize::try_from(cpu)
            && cpu < MAX_CPUS
        {
            return usize::from(CPU_SHARD[cpu].load(Ordering::Relaxed));
        }
    }
    0
}

/// 登记 CPU 拓扑：`cpu_node` 是 (CPU 号, NUMA 节点号)，`l2_share` 是一个逻辑 CPU 分到的 L2 字节数。
pub(crate) fn configure(cpu_node: &[(usize, usize)], l2_share: Option<usize>) {
    let mut nodes = 0u64;
    for &(cpu, node) in cpu_node {
        let s = node % SHARDS;
        nodes |= 1 << s;
        if cpu < MAX_CPUS {
            CPU_SHARD[cpu].store(s as u8, Ordering::Relaxed);
        }
    }
    MULTI_NODE.store(nodes.count_ones() > 1, Ordering::Relaxed);
    if let Some(b) = l2_share.filter(|&b| b > 0) {
        BUDGET.store(b, Ordering::Relaxed);
    }
}

/// 测试用：假装每个 CPU 是一个节点（线程在 CPU 间迁移时就会碰到不同的分片），并设线程缓存上限。
#[doc(hidden)]
pub fn small_cache_simulate_numa(budget: usize) {
    let cpus: Vec<(usize, usize)> = (0..MAX_CPUS).map(|c| (c, c)).collect();
    configure(&cpus, Some(budget));
}

/// 一个线程的缓存：每档一条空闲链表、长度和上限，正在切的大块（下一块的位置、剩下几块），
/// 以及链表里的总字节数。
struct Cache {
    head: [Cell<*mut Node>; CLASSES],
    len: [Cell<usize>; CLASSES],
    max: [Cell<usize>; CLASSES],
    bump: [Cell<*mut u8>; CLASSES],
    left: [Cell<usize>; CLASSES],
    bytes: Cell<usize>,
}

thread_local! {
    static CACHE: Cache = const {
        Cache {
            head: [const { Cell::new(ptr::null_mut()) }; CLASSES],
            len: [const { Cell::new(0) }; CLASSES],
            max: [const { Cell::new(BATCH) }; CLASSES],
            bump: [const { Cell::new(ptr::null_mut()) }; CLASSES],
            left: [const { Cell::new(0) }; CLASSES],
            bytes: Cell::new(0),
        }
    };
}

impl Cache {
    #[inline]
    #[allow(unsafe_code)]
    unsafe fn alloc(&self, c: usize) -> *mut u8 {
        let head = self.head[c].get();
        if !head.is_null() {
            // SAFETY: 链表里的块都是本缓存独占的空闲块，头 8 字节是 next。
            let next = unsafe { (*head).next };
            #[cfg(target_arch = "x86_64")]
            if !next.is_null() {
                // SAFETY: _mm_prefetch 仅向硬件发出 L1 预取提示，next 非空且指向本缓存独占的下一空闲节点。
                unsafe {
                    core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(
                        next.cast::<i8>(),
                    );
                }
            }
            self.head[c].set(next);
            self.len[c].set(self.len[c].get() - 1);
            self.bytes.set(self.bytes.get() - SIZES[c]);
            return head.cast();
        }
        // SAFETY: 由调用方保证 c < CLASSES。
        unsafe { self.refill(c) }
    }

    /// 链表空了：先接着切手上的大块，切完了从本节点的全局池取一批，再没有才向系统要新的大块。
    #[cold]
    #[allow(unsafe_code)]
    unsafe fn refill(&self, c: usize) -> *mut u8 {
        let size = SIZES[c];
        let left = self.left[c].get();
        if left > 0 {
            let p = self.bump[c].get();
            self.left[c].set(left - 1);
            // SAFETY: 还剩 left 块，下一块在大块之内。
            self.bump[c].set(unsafe { p.add(size) });
            return p;
        }
        // 反复来要说明这个线程确实常用这一档，多留一批
        self.max[c].set(self.max[c].get().saturating_add(BATCH));
        // SAFETY: shard()[c] 为有效静态 Pool，pop 返回独占的空闲批或 null。
        let first = unsafe { shard()[c].pop() };
        if !first.is_null() {
            // SAFETY: 摘下来的是一条以 null 结尾的链，归本缓存所有；块是本线程马上要用的，
            // 在锁外数一遍顺便把它们拉进缓存。
            let rest = unsafe { (*first).next };
            let mut n = 0;
            let mut p = rest;
            while !p.is_null() {
                n += 1;
                // SAFETY: 链表节点头 8 字节为 next。
                p = unsafe { (*p).next };
            }
            self.head[c].set(rest);
            self.len[c].set(n);
            self.bytes.set(self.bytes.get() + n * size);
            return first.cast();
        }
        let home_shard = current_shard();
        // SAFETY: c < CLASSES，alloc_chunk 返回带 ChunkHeader 的 64 KiB 大块首可用块与总块数。
        let Some((first, total_blocks)) = (unsafe { alloc_chunk(c, home_shard) }) else {
            return ptr::null_mut();
        };
        // 切块的是本线程，按 Linux 的首次触碰，这块内存落在本线程所在的节点上。
        // SAFETY: total_blocks >= 127，第二块仍在 64 KiB 大块之内。
        self.bump[c].set(unsafe { first.add(size) });
        self.left[c].set(total_blocks - 1);
        first
    }

    #[inline]
    #[allow(unsafe_code)]
    unsafe fn free(&self, c: usize, p: *mut u8) {
        // SAFETY: 由调用方保证 p 归属第 c 档且已不再使用。
        let (len, bytes) = unsafe { self.free_quiet(c, p) };
        if len > self.max[c].get() || bytes > BUDGET.load(Ordering::Relaxed) {
            // SAFETY: c < CLASSES。
            unsafe { self.spill(c) };
        }
    }

    /// 挂回链表，不看上限；返回这一档的长度和总字节数。
    #[inline]
    #[allow(unsafe_code)]
    unsafe fn free_quiet(&self, c: usize, p: *mut u8) -> (usize, usize) {
        let node = p.cast::<Node>();
        // SAFETY: p 是本分配器分出去、调用方已经不再使用的一块，至少 16 字节。
        unsafe { (&raw mut (*node).next).write(self.head[c].get()) };
        self.head[c].set(node);
        let len = self.len[c].get() + 1;
        self.len[c].set(len);
        let bytes = self.bytes.get() + SIZES[c];
        self.bytes.set(bytes);
        (len, bytes)
    }

    /// 这一档留得比线程用得多，或者整个线程缓存超出了它那份 L2：挪一批到全局池；
    /// 超出 L2 的话每档都挪走一半。
    #[cold]
    #[allow(unsafe_code)]
    unsafe fn spill(&self, c: usize) {
        let pools = shard();
        if self.len[c].get() > self.max[c].get() {
            // SAFETY: c < CLASSES。
            unsafe { self.release(pools, c, BATCH) };
        }
        if self.bytes.get() > BUDGET.load(Ordering::Relaxed) {
            for c in 0..CLASSES {
                let n = self.len[c].get().div_ceil(2);
                // SAFETY: c < CLASSES。
                unsafe { self.release(pools, c, n) };
            }
        }
    }

    /// 从第 c 档摘下 n 块，按批挂到全局池。
    #[allow(unsafe_code)]
    unsafe fn release(&self, pools: &[Pool; CLASSES], c: usize, mut n: usize) {
        while n > 0 {
            let mut head = self.head[c].get();
            // SAFETY: head 是本线程独占的空闲链表。
            let (first, k) = unsafe { take(&mut head, n.min(BATCH)) };
            if k == 0 {
                return;
            }
            self.head[c].set(head);
            self.len[c].set(self.len[c].get() - k);
            self.bytes.set(self.bytes.get() - k * SIZES[c]);
            // SAFETY: first 是以 null 结尾的独占空闲链。
            unsafe { pools[c].push(first) };
            n -= k;
        }
    }

    /// 将当前线程缓存（含未切完的大块剩余部分）全部归还全局池。
    #[allow(unsafe_code)]
    unsafe fn flush_to_pools(&self) {
        let pools = shard();
        for (c, &size) in SIZES.iter().enumerate() {
            for _ in 0..self.left[c].replace(0) {
                let p = self.bump[c].get();
                // SAFETY: 大块里还没分出去的一块。
                self.bump[c].set(unsafe { p.add(size) });
                // SAFETY: p 独占且大小 >= 16 B。
                unsafe { self.free_quiet(c, p) };
            }
            self.bump[c].set(ptr::null_mut());
            let n = self.len[c].get();
            // SAFETY: 归还本线程该档全部空闲块。
            unsafe { self.release(pools, c, n) };
        }
    }
}

impl Drop for Cache {
    /// 线程退出：缓存整体还给所在节点的全局池。
    fn drop(&mut self) {
        // SAFETY: 线程退出独占自身 TLS Cache，将空闲链与未切完余块归还全局池。
        #[allow(unsafe_code)]
        unsafe {
            self.flush_to_pools();
        }
    }
}

/// 从链表 `head` 头上摘下最多 `n` 块：返回摘下的那条链（以 null 结尾）和块数。
/// 只在锁外、对线程自己的链表用。
#[allow(unsafe_code)]
unsafe fn take(head: &mut *mut Node, n: usize) -> (*mut Node, usize) {
    let first = *head;
    if first.is_null() {
        return (first, 0);
    }
    let mut last = first;
    let mut count = 1;
    // SAFETY: 链上的块都是空闲块，头 8 字节是 next。
    while count < n && !unsafe { (*last).next }.is_null() {
        // SAFETY: 同上。
        last = unsafe { (*last).next };
        count += 1;
    }
    // SAFETY: 同上。
    *head = unsafe { (*last).next };
    // SAFETY: 同上。
    unsafe { (*last).next = ptr::null_mut() };
    (first, count)
}

/// 线程缓存已经销毁（线程退出途中）时直接走全局池：摘一批，留一块，其余挂回去；
/// 若全局池也空，则分配新的 `64 KiB` [`ChunkHeader`] 大块并将余块按批挂入全局池。
#[allow(unsafe_code)]
unsafe fn global_alloc(c: usize) -> *mut u8 {
    let home_shard = current_shard();
    let pools = &POOLS[home_shard];
    // SAFETY: pools[c] 有效。
    let first = unsafe { pools[c].pop() };
    if !first.is_null() {
        // SAFETY: first 是独占的一批。
        let rest = unsafe { (*first).next };
        if !rest.is_null() {
            // SAFETY: rest 仍是以 null 结尾的独占批链。
            unsafe { pools[c].push(rest) };
        }
        return first.cast();
    }
    // SAFETY: c < CLASSES，分配 64 KiB ChunkHeader 大块并将余块按 BATCH 成批入池。
    let Some((first_ptr, total_blocks)) = (unsafe { alloc_chunk(c, home_shard) }) else {
        return ptr::null_mut();
    };
    let size = SIZES[c];
    let mut rem = total_blocks - 1;
    // SAFETY: 紧邻 first_ptr 的下一块仍在 64 KiB 大块内。
    let mut cur = unsafe { first_ptr.add(size) };
    while rem > 0 {
        let batch_len = rem.min(BATCH);
        let batch_head = cur.cast::<Node>();
        let mut prev = batch_head;
        for _ in 1..batch_len {
            // SAFETY: 连续未分出的小块均位于同一个 64 KiB 大块内。
            cur = unsafe { cur.add(size) };
            let next_node = cur.cast::<Node>();
            // SAFETY: prev 指向大块内独占空闲小块。
            unsafe { (&raw mut (*prev).next).write(next_node) };
            prev = next_node;
        }
        // SAFETY: 切下一批起始位置（或块尾，不解引用）。
        cur = unsafe { cur.add(size) };
        // SAFETY: 批尾节点 next 置 null。
        unsafe { (&raw mut (*prev).next).write(ptr::null_mut()) };
        // SAFETY: batch_head 为新切出的独占批链。
        unsafe { pools[c].push(batch_head) };
        rem -= batch_len;
    }
    first_ptr
}

static DRAIN_LOCK: AtomicBool = AtomicBool::new(false);

struct DrainGuard;

impl Drop for DrainGuard {
    fn drop(&mut self) {
        DRAIN_LOCK.store(false, Ordering::Release);
    }
}

#[allow(unsafe_code)]
unsafe fn drain_account_node(node: *mut Node, c: usize, touched: &mut *mut ChunkHeader) {
    let hdr = ((node as usize) & !(CHUNK - 1)) as *mut ChunkHeader;
    // SAFETY: 所有 SmallCache 管辖的小块均出自 64 KiB 对齐 ChunkHeader 大块。
    unsafe {
        debug_assert_eq!((*hdr).magic, CHUNK_MAGIC);
        debug_assert_eq!((*hdr).class as usize, c);
        if (*hdr).drain_count == 0 {
            (*hdr).next_touched = *touched;
            *touched = hdr;
        }
        (*hdr).drain_count += 1;
        (&raw mut (*node).next).write((*hdr).drain_head);
        (*hdr).drain_head = node;
    }
}

/// 小块分配缓存。只应该由 pagesift 自己的可执行程序用作全局分配器（`#[global_allocator]`）；
/// Python、Node 绑定跑在别人的进程里，不替宿主换分配器。
pub struct SmallCache;

impl SmallCache {
    /// 零堆分配整块回收：先刷新当前线程 TLS 缓存，再排空各分片全局池，
    /// 凡集齐全部小块（`drain_count == total_blocks`）的 `64 KiB` 大块直接归还操作系统，
    /// 其余仍含活跃对象的散落小块按批放回原属分片。返回本次归还系统的总字节数。
    pub fn drain_global_pools() -> usize {
        let mut spins = 0u32;
        while DRAIN_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while DRAIN_LOCK.load(Ordering::Relaxed) {
                spins = spins.saturating_add(1);
                if spins < OVERFLOW_SPINS {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        }
        let _guard = DrainGuard;

        let _ = CACHE.try_with(|k| {
            // SAFETY: 当前线程独占自身 TLS Cache，无堆分配归还全局池。
            #[allow(unsafe_code)]
            unsafe {
                k.flush_to_pools();
            }
        });

        let mut reclaimed = 0usize;
        for c in 0..CLASSES {
            let mut touched: *mut ChunkHeader = ptr::null_mut();
            for shard_pools in &POOLS {
                let pool = &shard_pools[c];
                if let Some(mut slot_idx) = pool.pop_all_slots() {
                    loop {
                        let next_plus_one =
                            pool.slots[slot_idx].next_plus_one.load(Ordering::Relaxed);
                        // SAFETY: pop_all_slots 成功后当前线程独占此 slot链，且 Acquire 同步于推入者的 Release。
                        #[allow(unsafe_code)]
                        let mut p = unsafe { *pool.slots[slot_idx].head.get() };
                        pool.push_stack(&pool.free_slots, slot_idx);
                        while !p.is_null() {
                            // SAFETY: p 是刚从全局池独占摘出的空闲块，头 8 字节为 next。
                            #[allow(unsafe_code)]
                            unsafe {
                                let next = (*p).next;
                                drain_account_node(p, c, &mut touched);
                                p = next;
                            }
                        }
                        if next_plus_one == 0 {
                            break;
                        }
                        slot_idx = (next_plus_one - 1) as usize;
                    }
                }
                // SAFETY: drain_overflow 在 overflow_lock 保护下摘出全部溢出批。
                #[allow(unsafe_code)]
                let mut batch = unsafe { pool.drain_overflow() };
                while !batch.is_null() {
                    // SAFETY: batch 为溢出链上的独占批头。
                    #[allow(unsafe_code)]
                    unsafe {
                        let next_batch = (*batch).next_batch;
                        let mut p = batch;
                        while !p.is_null() {
                            let next = (*p).next;
                            drain_account_node(p, c, &mut touched);
                            p = next;
                        }
                        batch = next_batch;
                    }
                }
            }

            let mut hdr = touched;
            while !hdr.is_null() {
                // SAFETY: hdr 指向的 ChunkHeader 当前由本函数在 DRAIN_LOCK 内独占读写 drain_* 字段；
                // 仅当 drain_count == total_blocks（100% 块均已被本函数摘出、外部零活跃引用）时释放整块。
                #[allow(unsafe_code)]
                unsafe {
                    let next_hdr = (*hdr).next_touched;
                    (*hdr).next_touched = ptr::null_mut();
                    if (*hdr).drain_count == (*hdr).total_blocks {
                        (*hdr).magic = 0;
                        System.dealloc(
                            hdr.cast::<u8>(),
                            Layout::from_size_align_unchecked(CHUNK, CHUNK),
                        );
                        reclaimed += CHUNK;
                    } else {
                        (*hdr).drain_count = 0;
                        let mut list = (*hdr).drain_head;
                        (*hdr).drain_head = ptr::null_mut();
                        let home = usize::from((*hdr).home_shard) % SHARDS;
                        let pools = &POOLS[home];
                        while !list.is_null() {
                            let (batch, _) = take(&mut list, BATCH);
                            pools[c].push(batch);
                        }
                    }
                    hdr = next_hdr;
                }
            }
        }
        reclaimed
    }
}

// SAFETY: 小块从 64 KiB 对齐大块（64B ChunkHeader 后）按 16 的倍数切出，满足 ≤ 16 的对齐；同一块在被释放之前
// 不会再分出去；其余请求原样交给 System。
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for SmallCache {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match class(layout) {
            Some(c) => CACHE
                .try_with(|k| {
                    // SAFETY: class(layout) 保证 c < CLASSES 且 SIZES[c] >= layout.size()、对齐 <= 16；
                    // CACHE 为 const 初始化的线程局部实例，try_with 与 k.alloc 均不重入 GlobalAlloc，当前线程独占 k。
                    unsafe { k.alloc(c) }
                })
                .unwrap_or_else(|_| {
                    // SAFETY: 仅在 TLS 析构回退时执行；c < CLASSES，global_alloc 只操作无锁静态池或 System.alloc，不重入 SmallCache。
                    unsafe { global_alloc(c) }
                }),
            None => {
                // SAFETY: 由 GlobalAlloc::alloc 契约保证 layout.size() > 0；此分支与 dealloc/realloc 的 None 分支对称直通 System。
                unsafe { System.alloc(layout) }
            }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        match class(layout) {
            Some(c) => {
                // SAFETY: 调用方保证 p 由 SmallCache 以相同 layout 分配且不再使用；class(layout) == Some(c) 保证归属第 c 档，当前线程独占 k。
                if CACHE.try_with(|k| unsafe { k.free(c, p) }).is_err() {
                    let node = p.cast::<Node>();
                    // SAFETY: 调用方不再使用 p；单块成一批。
                    unsafe {
                        (&raw mut (*node).next).write(ptr::null_mut());
                        shard()[c].push(node);
                    }
                }
            }
            None => {
                // SAFETY: class(layout) == None 说明 p 由 System 以相同 layout 分配，且调用方已放弃所有访问权。
                unsafe { System.dealloc(p, layout) }
            }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if class(layout).is_none() {
            // SAFETY: class(layout) == None 时直通 System.alloc_zeroed；调用方保证 layout.size() > 0。
            return unsafe { System.alloc_zeroed(layout) };
        }
        // SAFETY: 调用方保证 GlobalAlloc::alloc_zeroed 的 layout.size() > 0 前提。
        let p = unsafe { self.alloc(layout) };
        if !p.is_null() {
            // SAFETY: p 非空且由本分配器刚分配，至少独占 SIZES[c] >= layout.size() 字节可写。
            unsafe { ptr::write_bytes(p, 0, layout.size()) };
        }
        p
    }

    #[inline]
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: 调用方保证 new_size 按 layout 的对齐取整后不溢出。
        let new = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        match (class(layout), class(new)) {
            // 同一档：块本来就够大
            (Some(a), Some(b)) if a == b => p,
            // 都是大块：让系统原地扩
            (None, None) => {
                // SAFETY: 原 layout 与 new 均属大块（由 System 分配），调用方保证 p 活跃且 new_size 对齐不溢出。
                unsafe { System.realloc(p, layout, new_size) }
            }
            _ => {
                // SAFETY: new 已由调用方保证对齐取整不溢出，且按 GlobalAlloc::realloc 契约 new_size > 0。
                let q = unsafe { self.alloc(new) };
                if !q.is_null() {
                    // SAFETY: q 刚分配且与 p 互斥，二者分别至少有 layout.size() / new_size 字节可读/写；拷贝后以原 layout 归还 p。
                    unsafe {
                        ptr::copy_nonoverlapping(p, q, layout.size().min(new_size));
                        self.dealloc(p, layout);
                    }
                }
                q
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_small_size_maps_to_the_smallest_class_that_fits() {
        for size in 1..=MAX_SMALL {
            let c = class(Layout::from_size_align(size, 8).unwrap()).unwrap();
            assert!(SIZES[c] >= size, "{size}");
            assert!(c == 0 || SIZES[c - 1] < size, "{size}");
        }
        assert_eq!(class(Layout::from_size_align(0, 1).unwrap()), Some(0));
        assert_eq!(class(Layout::from_size_align(513, 8).unwrap()), None);
        assert_eq!(class(Layout::from_size_align(64, 32).unwrap()), None);
    }

    #[test]
    fn a_node_fits_in_the_smallest_block_and_pools_do_not_share_lines() {
        assert!(std::mem::size_of::<Node>() <= SIZES[0]);
        assert_eq!(std::mem::align_of::<Pool>(), 128);
    }
}
