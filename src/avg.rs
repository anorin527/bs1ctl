//! 与官方 `Util.Algorithm.AvgStack` 一致的滑动平均，用于实时转速显示。
//!
//! 设备通过 0xEF 上报的实测转速以 100 RPM 为粒度，直接显示会“一跳一跳”。
//! 官方做法是把最近 10 个非零实测值取整数平均后显示，这里复刻同一算法。

/// 官方默认窗口长度。
pub const DEFAULT_WINDOW: usize = 10;

/// 环形缓冲滑动平均（忽略 0，整数除法）。
#[derive(Clone)]
pub struct AvgStack {
    max: usize,
    cache: [u16; 32],
    iter: usize,
}

impl Default for AvgStack {
    fn default() -> Self {
        Self::new()
    }
}

impl AvgStack {
    pub fn new() -> Self {
        Self::with_window(DEFAULT_WINDOW)
    }

    pub fn with_window(max: usize) -> Self {
        let max = max.clamp(1, 32);
        Self {
            max,
            cache: [0; 32],
            iter: 0,
        }
    }

    pub fn window(&self) -> usize {
        self.max
    }

    pub fn clear(&mut self) {
        self.cache = [0; 32];
        self.iter = 0;
    }

    /// 推入一个实测值；0 表示停机/无效帧，不参与平均（与官方一致）。
    pub fn push(&mut self, value: u16) {
        if value != 0 {
            self.cache[self.iter] = value;
            self.iter += 1;
            if self.iter >= self.max {
                self.iter = 0;
            }
        }
    }

    /// 非零样本的整数平均；无样本时为 0。
    pub fn avg(&self) -> u16 {
        let mut sum: u32 = 0;
        let mut count: u32 = 0;
        for &v in self.cache.iter().take(self.max) {
            if v != 0 {
                sum += v as u32;
                count += 1;
            }
        }
        if count == 0 {
            0
        } else {
            (sum / count) as u16
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zeros_are_ignored() {
        let mut a = AvgStack::new();
        a.push(0);
        a.push(0);
        assert_eq!(a.avg(), 0);
        a.push(1300);
        a.push(0);
        assert_eq!(a.avg(), 1300);
    }

    #[test]
    fn averages_last_window() {
        let mut a = AvgStack::with_window(4);
        for v in [1300u16, 1400, 1500, 1600] {
            a.push(v);
        }
        assert_eq!(a.avg(), 1450);
        a.push(2000); // 覆盖最早的 1300
        assert_eq!(a.avg(), (1400 + 1500 + 1600 + 2000) / 4);
    }

    #[test]
    fn duplicate_samples_creep_towards_new_value() {
        let mut a = AvgStack::new();
        for _ in 0..10 {
            a.push(1300);
        }
        assert_eq!(a.avg(), 1300);
        a.push(1400);
        assert_eq!(a.avg(), 1310); // (9*1300 + 1400)/10
    }

    #[test]
    fn window_is_clamped_to_buffer() {
        let a = AvgStack::with_window(99);
        assert_eq!(a.window(), 32);
        let b = AvgStack::with_window(0);
        assert_eq!(b.window(), 1);
    }
}
