//! 零 `unsafe` 无锁单生产者单消费者（SPSC）PCM 音频环形缓冲区
//!
//! # 设计原理
//! - **实现初衷**：替代 `std::sync::mpsc::sync_channel<Vec<f32>>` 与回收池双通道，
//!   彻底消除 `cpal` 实时音频硬件回调线程中的互斥锁竞争、条件变量唤醒与堆内存分配。
//! - **核心优势**：
//!   1. 底层采用 `Box<[AtomicU32]>`（通过 `f32::to_bits` / `f32::from_bits` 无损编解码），
//!      100% safe Rust 实现、零 `unsafe` 块、零外部依赖；
//!   2. 读写指针以 `#[repr(align(64))]` 隔离缓存行消除伪共享（False Sharing），
//!      借助 `Acquire` / `Release` 内存序保证严格单调同步；
//!   3. 支持 `SpscProducer` 析构时原子通知断流，供工作线程优雅排空在途采样后退出。
//! - **代价与局限**：容量固定为 2 的幂次；无数据时消费端通过短周期休眠轮询等待，
//!   最坏唤醒延迟约 5ms（完全满足语音识别与波形刷新实时性需求）。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// 默认 PCM 环形缓冲区容量（65,536 采样点 = 16kHz 下约 4.1 秒音频，占 256 KiB）
pub const DEFAULT_RING_CAPACITY: usize = 65_536;

/// 消费端无数据等待时的轮询休眠步长
const POLL_SLEEP_INTERVAL: Duration = Duration::from_millis(5);

/// 缓存行对齐的原子索引包装，防止读写指针在同一缓存行上发生伪共享
#[repr(align(64))]
struct CachePaddedUsize(AtomicUsize);

struct RingShared {
    buf: Box<[AtomicU32]>,
    mask: usize,
    capacity: usize,
    head: CachePaddedUsize,
    tail: CachePaddedUsize,
    producer_closed: AtomicBool,
}

/// 无锁 SPSC 环形缓冲区的阻塞状态返回
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpscRecvResult {
    /// 成功读取到指定数量的采样点
    Data(usize),
    /// 在指定超时窗口内未等到任何新采样
    Timeout,
    /// 生产者端已析构关闭且缓冲区已排空
    Disconnected,
}

/// 创建一对绑定同一环形缓冲区的 `(SpscProducer, SpscConsumer)`
///
/// 若传入容量非 2 的幂次或小于 2，则自动向上取整至最近 2 的幂次（最小为 2）。
pub fn pcm_ring_buffer(capacity: usize) -> (SpscProducer, SpscConsumer) {
    let cap = capacity.max(2).next_power_of_two();
    let mut vec = Vec::with_capacity(cap);
    for _ in 0..cap {
        vec.push(AtomicU32::new(0));
    }
    let shared = Arc::new(RingShared {
        buf: vec.into_boxed_slice(),
        mask: cap - 1,
        capacity: cap,
        head: CachePaddedUsize(AtomicUsize::new(0)),
        tail: CachePaddedUsize(AtomicUsize::new(0)),
        producer_closed: AtomicBool::new(false),
    });
    (
        SpscProducer {
            shared: Arc::clone(&shared),
        },
        SpscConsumer { shared },
    )
}

/// 实时音频采集线程专用的无锁写入端
pub struct SpscProducer {
    shared: Arc<RingShared>,
}

impl SpscProducer {
    /// 无锁写入一段 `f32` PCM 采样切片，返回实际成功写入的采样点数
    ///
    /// 若缓冲区剩余空间不足，仅写入可容纳的前缀采样并立即返回，绝不阻塞实时音频线程。
    pub fn push_slice(&mut self, samples: &[f32]) -> usize {
        if samples.is_empty() {
            return 0;
        }
        let head = self.shared.head.0.load(Ordering::Acquire);
        let tail = self.shared.tail.0.load(Ordering::Relaxed);
        let free = self.shared.capacity.saturating_sub(tail.wrapping_sub(head));
        let to_write = free.min(samples.len());
        if to_write == 0 {
            return 0;
        }

        let mask = self.shared.mask;
        for (i, &sample) in samples[..to_write].iter().enumerate() {
            let slot = tail.wrapping_add(i) & mask;
            self.shared.buf[slot].store(sample.to_bits(), Ordering::Relaxed);
        }

        self.shared
            .tail
            .0
            .store(tail.wrapping_add(to_write), Ordering::Release);
        to_write
    }
}

impl Drop for SpscProducer {
    fn drop(&mut self) {
        self.shared.producer_closed.store(true, Ordering::Release);
    }
}

/// 工作线程专用的无锁读取端
pub struct SpscConsumer {
    shared: Arc<RingShared>,
}

impl SpscConsumer {
    /// 判断环形缓冲区当前是否为空
    #[inline]
    pub fn is_empty(&self) -> bool {
        let head = self.shared.head.0.load(Ordering::Relaxed);
        let tail = self.shared.tail.0.load(Ordering::Acquire);
        head == tail
    }

    /// 非阻塞批量读取最多 `max_samples` 个采样点追加到 `dst` 中，返回实际读取数量
    pub fn pop_into(&mut self, dst: &mut Vec<f32>, max_samples: usize) -> usize {
        if max_samples == 0 {
            return 0;
        }
        let head = self.shared.head.0.load(Ordering::Relaxed);
        let tail = self.shared.tail.0.load(Ordering::Acquire);
        let avail = tail.wrapping_sub(head);
        let to_read = avail.min(max_samples);
        if to_read == 0 {
            return 0;
        }

        dst.reserve(to_read);
        let mask = self.shared.mask;
        for i in 0..to_read {
            let slot = head.wrapping_add(i) & mask;
            let bits = self.shared.buf[slot].load(Ordering::Relaxed);
            dst.push(f32::from_bits(bits));
        }

        self.shared
            .head
            .0
            .store(head.wrapping_add(to_read), Ordering::Release);
        to_read
    }

    /// 带超时的读取最多 `max_samples` 个采样点到 `dst` 中（会先清空 `dst` 复用既有容量）
    pub fn recv_timeout_into(
        &mut self,
        dst: &mut Vec<f32>,
        max_samples: usize,
        timeout: Duration,
    ) -> SpscRecvResult {
        dst.clear();
        let deadline = Instant::now() + timeout;

        loop {
            let read = self.pop_into(dst, max_samples);
            if read > 0 {
                return SpscRecvResult::Data(read);
            }
            if self.shared.producer_closed.load(Ordering::Acquire) {
                // 再次检查防止在读取 producer_closed 与 tail 之间生产者写入了最后一帧
                let retry = self.pop_into(dst, max_samples);
                if retry > 0 {
                    return SpscRecvResult::Data(retry);
                }
                return SpscRecvResult::Disconnected;
            }
            let now = Instant::now();
            if now >= deadline {
                return SpscRecvResult::Timeout;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(POLL_SLEEP_INTERVAL));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spsc_basic_wraparound_and_backpressure() {
        let (mut tx, mut rx) = pcm_ring_buffer(8);
        assert!(rx.is_empty());

        // 写入 6 个元素，读取 4 个
        let written = tx.push_slice(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        assert_eq!(written, 6);
        let mut out = Vec::new();
        assert_eq!(rx.pop_into(&mut out, 4), 4);
        assert_eq!(out, vec![1.0, 2.0, 3.0, 4.0]);

        // 此时剩余 2 个，空闲 6 个；尝试写入 8 个应只写入 6 个（跨环回绕）
        let written2 = tx.push_slice(&[7.0, 8.0, 9.0, 10.0, 11.0, 12.0, 13.0, 14.0]);
        assert_eq!(written2, 6);

        out.clear();
        assert_eq!(rx.pop_into(&mut out, 16), 8);
        assert_eq!(out, vec![5.0, 6.0, 7.0, 8.0, 9.0, 10.0, 11.0, 12.0]);
        assert!(rx.is_empty());
    }

    #[test]
    fn test_spsc_drop_signals_disconnected_after_drain() {
        let (mut tx, mut rx) = pcm_ring_buffer(16);
        assert_eq!(tx.push_slice(&[0.5, 0.25]), 2);
        drop(tx);

        let mut out = Vec::new();
        assert_eq!(
            rx.recv_timeout_into(&mut out, 8, Duration::from_millis(50)),
            SpscRecvResult::Data(2)
        );
        assert_eq!(out, vec![0.5, 0.25]);

        assert_eq!(
            rx.recv_timeout_into(&mut out, 8, Duration::from_millis(50)),
            SpscRecvResult::Disconnected
        );
    }

    #[test]
    fn test_spsc_multithreaded_stream_integrity() {
        const TOTAL: usize = 50_000;
        let (mut tx, mut rx) = pcm_ring_buffer(1024);

        let producer_handle = std::thread::spawn(move || {
            let mut sent = 0usize;
            let mut batch = [0.0f32; 128];
            while sent < TOTAL {
                let n = (TOTAL - sent).min(batch.len());
                for (i, slot) in batch[..n].iter_mut().enumerate() {
                    *slot = (sent + i) as f32;
                }
                let wrote = tx.push_slice(&batch[..n]);
                sent += wrote;
                if wrote == 0 {
                    std::thread::yield_now();
                }
            }
        });

        let mut received = Vec::with_capacity(TOTAL);
        let mut buf = Vec::with_capacity(512);
        loop {
            match rx.recv_timeout_into(&mut buf, 512, Duration::from_millis(50)) {
                SpscRecvResult::Data(_) => received.extend_from_slice(&buf),
                SpscRecvResult::Timeout => continue,
                SpscRecvResult::Disconnected => break,
            }
        }
        producer_handle.join().expect("生产者线程应正常结束");

        assert_eq!(received.len(), TOTAL);
        for (idx, &val) in received.iter().enumerate() {
            assert_eq!(val, idx as f32, "第 {idx} 个采样点顺序或数值不一致");
        }
    }
}
