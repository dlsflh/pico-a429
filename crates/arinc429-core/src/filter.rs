//! ARINC 429 接收过滤模块 (no_std)
//!
//! 提供基于 256-bit `pass_mask` 位图的 O(1) Label 过滤模型（`1 = 放行, 0 = 丢弃`）。

use crate::label::Label;

/// 256-bit ARINC 429 接收 Label 放行位图 (`1 = pass, 0 = drop`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct LabelFilter {
    /// 每个 bit 对应一个八进制 Label (`0..=255`)，`1` 表示放行
    bitmap: [u32; 8],
}

impl Default for LabelFilter {
    fn default() -> Self {
        Self::pass_all()
    }
}

impl LabelFilter {
    /// 创建全放行位图（全 `1`）
    pub const fn pass_all() -> Self {
        Self {
            bitmap: [0xFFFF_FFFF; 8],
        }
    }

    /// 创建全屏蔽位图（全 `0`）
    pub const fn drop_all() -> Self {
        Self { bitmap: [0; 8] }
    }

    /// 从 256-bit `pass_mask` 直接构建
    pub const fn from_bitmap(bitmap: [u32; 8]) -> Self {
        Self { bitmap }
    }

    /// 从白名单 Label 集合编译为 `pass_mask`
    pub fn from_allow_labels(labels: &[Label]) -> Self {
        let mut filter = Self::drop_all();
        for &label in labels {
            filter.set_label(label, true);
        }
        filter
    }

    /// 从黑名单 Label 集合编译为 `pass_mask`
    pub fn from_block_labels(labels: &[Label]) -> Self {
        let mut filter = Self::pass_all();
        for &label in labels {
            filter.set_label(label, false);
        }
        filter
    }

    /// 设置或清除单个 Label 的放行位
    #[inline]
    pub fn set_label(&mut self, label: Label, pass: bool) {
        let octal = label.to_octal();
        let word_idx = (octal >> 5) as usize;
        let bit_mask = 1u32 << (octal & 31);
        if pass {
            self.bitmap[word_idx] |= bit_mask;
        } else {
            self.bitmap[word_idx] &= !bit_mask;
        }
    }

    /// 获取底层 256-bit `pass_mask`
    #[inline]
    pub const fn bitmap(&self) -> [u32; 8] {
        self.bitmap
    }

    /// 判断是否为默认全放行位图
    #[inline]
    pub fn is_pass_all(&self) -> bool {
        self.bitmap == [0xFFFF_FFFF; 8]
    }

    /// 统计允许放行的 Label 数量 (`0..=256`)
    pub fn pass_count(&self) -> u32 {
        self.bitmap.iter().map(|w| w.count_ones()).sum()
    }

    /// O(1) 判断给定 Label 是否放行
    #[inline(always)]
    pub fn matches(&self, label: Label) -> bool {
        let octal = label.to_octal();
        let word_idx = (octal >> 5) as usize;
        let bit_idx = octal & 31;
        (self.bitmap[word_idx] & (1u32 << bit_idx)) != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::word::ArincWord;

    #[test]
    fn test_pass_all_and_drop_all() {
        let all = LabelFilter::pass_all();
        assert!(all.is_pass_all());
        assert_eq!(all.pass_count(), 256);
        assert!(all.matches(Label::from_octal(0o000)));
        assert!(all.matches(Label::from_octal(0o310)));
        assert!(all.matches(Label::from_octal(0o377)));

        let none = LabelFilter::drop_all();
        assert!(!none.is_pass_all());
        assert_eq!(none.pass_count(), 0);
        assert!(!none.matches(Label::from_octal(0o000)));
        assert!(!none.matches(Label::from_octal(0o310)));
        assert!(!none.matches(Label::from_octal(0o377)));
    }

    #[test]
    fn test_allow_and_block_compilation_boundaries() {
        let allow = LabelFilter::from_allow_labels(&[
            Label::from_octal(0o000),
            Label::from_octal(0o203),
            Label::from_octal(0o310),
            Label::from_octal(0o377),
        ]);
        assert!(!allow.is_pass_all());
        assert_eq!(allow.pass_count(), 4);
        assert!(allow.matches(Label::from_octal(0o000)));
        assert!(allow.matches(Label::from_octal(0o203)));
        assert!(allow.matches(Label::from_octal(0o310)));
        assert!(allow.matches(Label::from_octal(0o377)));
        assert!(!allow.matches(Label::from_octal(0o100)));

        let block =
            LabelFilter::from_block_labels(&[Label::from_octal(0o000), Label::from_octal(0o377)]);
        assert!(!block.is_pass_all());
        assert_eq!(block.pass_count(), 254);
        assert!(!block.matches(Label::from_octal(0o000)));
        assert!(block.matches(Label::from_octal(0o310)));
        assert!(!block.matches(Label::from_octal(0o377)));
    }

    #[test]
    fn test_non_palindromic_raw_bus_word_bit_reversal_match() {
        // 工程八进制 0o310 (0xC8) 在物理线 LSB 先入低字节为 0x13 (0o023)
        let allow = LabelFilter::from_allow_labels(&[Label::from_octal(0o310)]);
        let raw_310 = 0xE048_D000u32 | 0x13u32;
        let raw_023 = 0xE048_D000u32 | 0xC8u32; // 总线 0xC8 对应八进制 0o023

        assert!(allow.matches(ArincWord::from_raw(raw_310).label()));
        assert!(!allow.matches(ArincWord::from_raw(raw_023).label()));
    }
}
