//! ベンチマーク用のカウントアロケータ

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// メモリ確保を数えるかどうか
static COUNTING: AtomicBool = AtomicBool::new(false);
/// 計測区間内の確保回数
static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
/// 計測区間内の確保バイト数
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

/// `System` アロケータにメモリ確保の回数とバイト数の計測を追加したアロケータ
pub struct CountingAllocator;

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        // SAFETY: 呼び出し元が `GlobalAlloc::alloc` の契約を満たしている
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record_allocation(layout.size());
        // SAFETY: 呼び出し元が `GlobalAlloc::alloc_zeroed` の契約を満たしている
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record_allocation(new_size);
        // SAFETY: 呼び出し元が `GlobalAlloc::realloc` の契約を満たしている
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: 呼び出し元が `GlobalAlloc::dealloc` の契約を満たしている
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// 確保回数と確保バイト数を記録する
fn record_allocation(size: usize) {
    if COUNTING.load(Ordering::Relaxed) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(size as u64, Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// 計測区間を 1 操作ずつ実行し、1 操作あたりの確保回数と確保バイト数を返す
///
/// 確保バイト数は `alloc` / `alloc_zeroed` / `realloc` に要求されたサイズを加算し、
/// `dealloc` による解放は数えない。`setup` の実行中は計測しない。事前に作成した値を
/// 操作へ渡すケース (送信バッファに積まれたボディなど) で、セットアップの確保が
/// 結果に混ざらないようにするため。
pub fn measure_with_setup<S, R, F>(iterations: u64, mut setup: S, mut op: F) -> (f64, f64)
where
    S: FnMut() -> R,
    F: FnMut(R),
{
    ALLOCATIONS.store(0, Ordering::Relaxed);
    ALLOCATED_BYTES.store(0, Ordering::Relaxed);
    for _ in 0..iterations {
        COUNTING.store(false, Ordering::Relaxed);
        let input = setup();
        COUNTING.store(true, Ordering::Relaxed);
        op(input);
        COUNTING.store(false, Ordering::Relaxed);
    }
    let allocations = ALLOCATIONS.load(Ordering::Relaxed);
    let bytes = ALLOCATED_BYTES.load(Ordering::Relaxed);
    (
        allocations as f64 / iterations as f64,
        bytes as f64 / iterations as f64,
    )
}
