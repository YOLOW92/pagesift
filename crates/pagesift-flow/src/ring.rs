//! 无锁任务队列原语：固定 128B 内联任务槽位 [`InlineJob`] 与 Vyukov 有界无锁 MPMC 环形缓冲 [`BoundedRing`]。
//!
//! 所有 `unsafe` 操作（类型擦除内联闭包的就地构造/调用/析构与环形缓冲单槽位原子交接）均严格封装在本模块内。

use std::cell::{Cell, UnsafeCell};
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit, align_of, size_of};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

// [协议] 内联载荷字节数 112（与 call_fn/drop_fn 两个函数指针合计精确占满 128B 缓存行）
const INLINE_BYTES: usize = 112;
// [协议] 内联存储最大对齐 16 字节，覆盖常规闭包捕获布局
const INLINE_ALIGN: usize = 16;
// [协议] InlineJob 总大小固定为 128 字节（x86/Apple 相邻缓存行宽度）
const INLINE_JOB_SIZE: usize = 128;

/// 固定 128 字节任务槽位：小闭包直接内联存储（零堆分配），超大闭包自动退回单次 `Box`。
///
/// 并发契约：`InlineJob` 仅实现 `Send` 而不实现 `Sync`（`!Sync`）。
/// [`InlineJob::new`] 仅约束闭包满足 `FnOnce() + Send + 'static`（允许捕获 `Cell`/`RefCell` 等 `!Sync` 状态），
/// 因此必须禁止通过 `&InlineJob` 在多线程间共享引用，由 `_not_sync` 零尺寸标记与下方静态断言共同保证。
#[repr(C, align(16))]
pub(crate) struct InlineJob {
    storage: [MaybeUninit<u8>; INLINE_BYTES],
    call_fn: unsafe fn(*mut u8),
    drop_fn: unsafe fn(*mut u8),
    _not_sync: PhantomData<Cell<()>>,
}

const _: () = assert!(size_of::<InlineJob>() == INLINE_JOB_SIZE);

// SAFETY: InlineJob::new 仅接收满足 `Send + 'static` 的闭包，无论内联还是 Box 持有，跨线程转移所有权均安全。
// 刻意不实现 `Sync`（由 `_not_sync: PhantomData<Cell<()>>` 阻断自动派生）。
#[allow(unsafe_code)]
unsafe impl Send for InlineJob {}

// 编译期静态断言：`InlineJob` 必须为 `Send` 且必须为 `!Sync`。
const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<InlineJob>();

    trait AmbiguousIfSync<A> {
        const IS_NOT_SYNC: () = ();
    }
    impl<T: ?Sized> AmbiguousIfSync<()> for T {}
    impl<T: ?Sized + Sync> AmbiguousIfSync<[u8; 0]> for T {}
    <InlineJob as AmbiguousIfSync<_>>::IS_NOT_SYNC
};

impl InlineJob {
    #[inline]
    pub(crate) fn new<F: FnOnce() + Send + 'static>(f: F) -> Self {
        let inline = size_of::<F>() <= INLINE_BYTES && align_of::<F>() <= INLINE_ALIGN;
        let mut job = Self {
            storage: [const { MaybeUninit::uninit() }; INLINE_BYTES],
            call_fn: if inline {
                call_inline::<F>
            } else {
                call_boxed::<F>
            },
            drop_fn: if inline {
                drop_inline::<F>
            } else {
                drop_boxed::<F>
            },
            _not_sync: PhantomData,
        };
        if inline {
            // SAFETY: storage 对齐 16 >= align_of::<F>() 且长度 112 >= size_of::<F>()；
            // 所有权完全移入 storage，后续由 call_inline 或 drop_inline 唯一消费一次。
            #[allow(unsafe_code)]
            unsafe {
                job.storage.as_mut_ptr().cast::<F>().write(f)
            };
        } else {
            let raw = Box::into_raw(Box::new(f));
            // SAFETY: storage 大小 >= size_of::<*mut F>() 且对齐 >= align_of::<*mut F>()；
            // 独占指针所有权移入 storage，后续由 call_boxed 或 drop_boxed 唯一消费一次。
            #[allow(unsafe_code)]
            unsafe {
                job.storage.as_mut_ptr().cast::<*mut F>().write(raw)
            };
        }
        job
    }

    #[inline]
    pub(crate) fn run(self) {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: ManuallyDrop 阻止 InlineJob::drop 执行，call_fn 精确消费并释放内联或堆上的 F；
        // 即使 F 执行期间 panic，F 也已通过 ptr::read/Box::from_raw 移出并在调用栈正常析构，无二次释放。
        #[allow(unsafe_code)]
        unsafe {
            (this.call_fn)(this.storage.as_mut_ptr().cast::<u8>())
        };
    }
}

impl Drop for InlineJob {
    fn drop(&mut self) {
        // SAFETY: 未经 run 消费的 InlineJob 析构时精确销毁一次内联或 Box 持有的未执行闭包。
        #[allow(unsafe_code)]
        unsafe {
            (self.drop_fn)(self.storage.as_mut_ptr().cast::<u8>())
        };
    }
}

// SAFETY: 调用方必须保证 ptr 指向已初始化且对齐的 F，并移交唯一所有权。
#[allow(unsafe_code)]
unsafe fn call_inline<F: FnOnce()>(ptr: *mut u8) {
    // SAFETY: 调用方保证 ptr 指向已初始化的 F 并移交唯一所有权。
    let f = unsafe { ptr.cast::<F>().read() };
    f();
}

// SAFETY: 调用方必须保证 ptr 指向已初始化且尚未消费的 F。
#[allow(unsafe_code)]
unsafe fn drop_inline<F>(ptr: *mut u8) {
    // SAFETY: 调用方保证 ptr 指向已初始化且尚未消费的 F。
    unsafe { ptr::drop_in_place(ptr.cast::<F>()) };
}

// SAFETY: 调用方必须保证 ptr 存有由 Box::into_raw 构造且尚未消费的独占 *mut F。
#[allow(unsafe_code)]
unsafe fn call_boxed<F: FnOnce()>(ptr: *mut u8) {
    // SAFETY: 调用方保证 ptr 存有由 Box::into_raw 构造的独占 *mut F。
    let boxed = unsafe { Box::from_raw(ptr.cast::<*mut F>().read()) };
    (*boxed)();
}

// SAFETY: 调用方必须保证 ptr 存有由 Box::into_raw 构造且尚未消费的独占 *mut F。
#[allow(unsafe_code)]
unsafe fn drop_boxed<F>(ptr: *mut u8) {
    // SAFETY: 调用方保证 ptr 存有由 Box::into_raw 构造且尚未消费的独占 *mut F。
    unsafe { drop(Box::from_raw(ptr.cast::<*mut F>().read())) };
}

#[repr(align(128))]
struct CellSlot<T> {
    seq: AtomicUsize,
    val: UnsafeCell<MaybeUninit<T>>,
}

#[repr(align(128))]
struct Padded<T>(T);

/// Vyukov 有界无锁 MPMC 环形队列。
pub(crate) struct BoundedRing<T> {
    mask: usize,
    buf: Box<[CellSlot<T>]>,
    tail: Padded<AtomicUsize>,
    head: Padded<AtomicUsize>,
}

// SAFETY: 序列号协议保证每个槽位在同一时刻至多由一个生产者写或一个消费者读，T: Send 允许安全跨线程所有权移交。
#[allow(unsafe_code)]
unsafe impl<T: Send> Send for BoundedRing<T> {}
// SAFETY: 同上，并发 push/pop 仅通过原子 seq 与 CAS 协调槽位所有权，无数据竞争。
#[allow(unsafe_code)]
unsafe impl<T: Send> Sync for BoundedRing<T> {}

impl<T> BoundedRing<T> {
    pub(crate) fn new(min_cap: usize) -> Self {
        let cap = min_cap.max(2).next_power_of_two();
        let buf = (0..cap)
            .map(|i| CellSlot {
                seq: AtomicUsize::new(i),
                val: UnsafeCell::new(MaybeUninit::uninit()),
            })
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            mask: cap - 1,
            buf,
            tail: Padded(AtomicUsize::new(0)),
            head: Padded(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn try_push(&self, val: T) -> Result<(), T> {
        let mut pos = self.tail.0.load(Ordering::Relaxed);
        loop {
            let cell = &self.buf[pos & self.mask];
            let seq = cell.seq.load(Ordering::Acquire);
            let dif = seq.wrapping_sub(pos) as isize;
            if dif == 0 {
                match self.tail.0.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: tail CAS 胜出赋予本线程对 cell.val 的独占写权，且 seq == pos 的 Acquire
                        // 已同步于上一任消费者的 Release，保证前值已读走。
                        #[allow(unsafe_code)]
                        unsafe {
                            (*cell.val.get()).write(val)
                        };
                        cell.seq.store(pos.wrapping_add(1), Ordering::Release);
                        return Ok(());
                    }
                    Err(obs) => pos = obs,
                }
            } else if dif < 0 {
                return Err(val);
            } else {
                pos = self.tail.0.load(Ordering::Relaxed);
            }
        }
    }

    pub(crate) fn try_pop(&self) -> Option<T> {
        let mut pos = self.head.0.load(Ordering::Relaxed);
        loop {
            let cell = &self.buf[pos & self.mask];
            let seq = cell.seq.load(Ordering::Acquire);
            let dif = seq.wrapping_sub(pos.wrapping_add(1)) as isize;
            if dif == 0 {
                match self.head.0.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: head CAS 胜出赋予本线程对 cell.val 的独占读权，且 seq == pos + 1 的 Acquire
                        // 已同步于生产者的 Release 写入。
                        #[allow(unsafe_code)]
                        let val = unsafe { (*cell.val.get()).assume_init_read() };
                        cell.seq
                            .store(pos.wrapping_add(self.mask + 1), Ordering::Release);
                        return Some(val);
                    }
                    Err(obs) => pos = obs,
                }
            } else if dif < 0 {
                return None;
            } else {
                pos = self.head.0.load(Ordering::Relaxed);
            }
        }
    }
}

impl<T> Drop for BoundedRing<T> {
    fn drop(&mut self) {
        while self.try_pop().is_some() {}
    }
}
