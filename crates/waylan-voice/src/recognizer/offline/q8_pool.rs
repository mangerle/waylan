//! 轻量级 4 线程常驻自旋工作池（专用于 Q8Matrix 解码流水线）
//!
//! # 设计原理
//! - **实现初衷**：自回归解码每步需执行上百次 `matvec`，若每次均调用 `rayon::par_chunks_mut`，
//!   会产生大量任务窃取与全核唤醒屏障开销并拉高 CPU 占用率。
//! - **核心优势**：在单次解码作用域（`std::thread::scope`）内维持固定 4 线程（1 主 + 3 辅）常驻，
//!   每次矩阵乘仅通过原子 `epoch` 与无重叠切片索引分发，同步延迟低于 1 微秒且可控 CPU 占用。
//! - **代价与局限**：同一时刻仅服务单个解码会话；退出作用域时确定性回收全部辅助线程。

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::q8_kernel::Q8Matrix;

const WORKER_COUNT: usize = 3;
const TOTAL_THREADS: usize = WORKER_COUNT + 1;

#[derive(Clone, Copy)]
struct MatvecTask {
    mat: *const Q8Matrix,
    x_q: *const i8,
    x_q_len: usize,
    x_s: *const f32,
    x_s_len: usize,
    out: *mut f32,
    out_len: usize,
}

impl Default for MatvecTask {
    fn default() -> Self {
        Self {
            mat: std::ptr::null(),
            x_q: std::ptr::null(),
            x_q_len: 0,
            x_s: std::ptr::null(),
            x_s_len: 0,
            out: std::ptr::null_mut(),
            out_len: 0,
        }
    }
}

struct SharedPoolState {
    task: UnsafeCell<MatvecTask>,
    epoch: AtomicUsize,
    done: AtomicUsize,
}

// SAFETY: `task` 仅在主线程递增 `epoch`（Release）前写入，工作线程读取后主线程等待 `done == WORKER_COUNT` 才修改下一次。
unsafe impl Sync for SharedPoolState {}

/// 常驻 4 线程矩阵向量乘执行器
pub(super) struct CpuMatvecPool<'env> {
    state: &'env SharedPoolState,
    x_scales: Vec<f32>,
    x_quants: Vec<i8>,
}

impl<'env> CpuMatvecPool<'env> {
    /// 在 `std::thread::scope` 中启动 3 个辅助线程并与主线程共同执行闭包的解码过程
    pub fn run<F, R>(max_in_dim: usize, f: F) -> R
    where
        F: FnOnce(&mut CpuMatvecPool<'_>) -> R,
    {
        let state = SharedPoolState {
            task: UnsafeCell::new(MatvecTask::default()),
            epoch: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
        };
        let state_ref = &state;

        std::thread::scope(|scope| {
            for tid in 1..=WORKER_COUNT {
                scope.spawn(move || worker_loop(state_ref, tid));
            }
            let mut pool = CpuMatvecPool {
                state: state_ref,
                x_scales: vec![0.0_f32; max_in_dim / 32 + 1],
                x_quants: vec![0_i8; max_in_dim],
            };
            let result = f(&mut pool);
            state_ref.epoch.store(usize::MAX, Ordering::Release);
            result
        })
    }

    /// 4 线程并行执行 `matvec`（所有线程仅访问互不重叠的 `out` 切片）
    pub fn matvec(&mut self, mat: &Q8Matrix, x: &[f32], out: &mut [f32]) {
        let groups = mat.out_dim / 4;
        if groups < 8 {
            mat.matvec(x, out);
            return;
        }
        let n_blocks = mat.in_dim / 32;
        if self.x_scales.len() < n_blocks {
            self.x_scales.resize(n_blocks, 0.0);
        }
        if self.x_quants.len() < mat.in_dim {
            self.x_quants.resize(mat.in_dim, 0);
        }
        mat.quantize_activation(
            x,
            &mut self.x_scales[..n_blocks],
            &mut self.x_quants[..mat.in_dim],
        );

        let task = MatvecTask {
            mat: mat as *const Q8Matrix,
            x_q: self.x_quants.as_ptr(),
            x_q_len: mat.in_dim,
            x_s: self.x_scales.as_ptr(),
            x_s_len: n_blocks,
            out: out.as_mut_ptr(),
            out_len: out.len(),
        };

        // SAFETY: 上一轮任务已完成且下一轮尚未通过 `epoch` 发布
        unsafe {
            *self.state.task.get() = task;
        }
        self.state.done.store(0, Ordering::Release);
        let next_epoch = self.state.epoch.load(Ordering::Relaxed).wrapping_add(1);
        self.state.epoch.store(next_epoch, Ordering::Release);

        execute_slice(task, 0);
        mat.matvec_tail(x, out);

        let mut spins = 0u32;
        while self.state.done.load(Ordering::Acquire) < WORKER_COUNT {
            spins += 1;
            if spins < 2048 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
}

fn worker_loop(state: &SharedPoolState, tid: usize) {
    let mut seen_epoch = 0usize;
    loop {
        let mut spins = 0u32;
        let cur = loop {
            let e = state.epoch.load(Ordering::Acquire);
            if e != seen_epoch {
                break e;
            }
            spins += 1;
            if spins < 2048 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        };
        if cur == usize::MAX {
            break;
        }
        seen_epoch = cur;

        // SAFETY: `epoch` 已以 Release 更新，主线程在 `done == WORKER_COUNT` 前不会重写 `task`
        let task = unsafe { *state.task.get() };
        execute_slice(task, tid);
        state.done.fetch_add(1, Ordering::Release);
    }
}

fn execute_slice(task: MatvecTask, tid: usize) {
    // SAFETY: 指针由调用方 `matvec` 在当前栈帧借用保证有效，且各线程写入 `out` 切片互不重叠
    unsafe {
        let mat = &*task.mat;
        let groups = mat.out_dim / 4;
        let chunk = groups.div_ceil(TOTAL_THREADS);
        let g_start = (tid * chunk).min(groups);
        let g_end = ((tid + 1) * chunk).min(groups);
        if g_start >= g_end {
            return;
        }
        let x_q = std::slice::from_raw_parts(task.x_q, task.x_q_len);
        let x_s = std::slice::from_raw_parts(task.x_s, task.x_s_len);
        let out = std::slice::from_raw_parts_mut(task.out, task.out_len);
        mat.matvec_group_range(x_q, x_s, g_start..g_end, out);
    }
}
