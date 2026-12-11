//! 确定性随机：SplitMix64 + FNV-1a 派生。引擎不碰系统时钟与 OS 随机源，
//! 这样才能「同 seed + 同日 + 同标签 ⇒ 同结果」，回放与测试才可复现。

/// SplitMix64 生成器（Steele et al., 2014）。
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// 以种子初始化。
    pub const fn new(seed: u64) -> Self {
        SplitMix64 { state: seed }
    }

    /// 下一个 64 位随机数。
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// `[0, n)` 内的下标；`n == 0` 返回 0。
    pub fn pick_index(&mut self, n: usize) -> usize {
        if n == 0 {
            return 0;
        }
        (self.next_u64() % n as u64) as usize
    }
}

/// FNV-1a 64 位散列（用于把标签、天数混进种子）。
pub fn fnv1a(label: &str) -> u64 {
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for byte in label.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// 派生某一天某用途的种子：`base ⊕ fnv1a(label) ⊕ day` 后跑一轮 SplitMix64 扩散。
pub fn derive_seed(base: u64, day: u32, label: &str) -> u64 {
    let mixed = base ^ fnv1a(label) ^ u64::from(day);
    SplitMix64::new(mixed).next_u64()
}

/// 从一个候选列表里按 seed/day/label 稳定挑一个下标。
pub fn pick_in(base: u64, day: u32, label: &str, len: usize) -> usize {
    let mut rng = SplitMix64::new(derive_seed(base, day, label));
    rng.pick_index(len)
}
