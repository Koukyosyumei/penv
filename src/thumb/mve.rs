use std::io::Write;

use crate::bus::Bus;

use super::{BranchException, Thumb};

#[derive(Clone, Copy)]
pub(super) enum VectorTransfer {
    Interleaved {
        count: usize,
        beat: usize,
        width: usize,
    },
    Contiguous {
        width: usize,
        lane_width: usize,
        offset: u32,
        add: bool,
    },
    GatherScatter {
        width: usize,
        offsets: usize,
        scaled: bool,
        immediate: Option<u32>,
    },
    Fpscr {
        offset: u32,
        add: bool,
    },
}

impl VectorTransfer {
    pub(super) fn decode(high: u32, low: u32) -> Option<Self> {
        if high & 0xffc0 == 0xfc80 && low & 0x1e1e == 0x1e00 {
            let count = if low & 1 == 0 { 2 } else { 4 };
            let beat = ((low >> 5) & 3) as usize;
            let size = ((low >> 7) & 3) as usize;
            return (size < 3 && beat < count).then_some(Self::Interleaved {
                count,
                beat,
                width: 1 << size,
            });
        }
        if high & 0xff60 == 0xed00 && low & 0xff80 == 0x2f80 {
            return Some(Self::Fpscr {
                offset: (low & 0x7f) * 4,
                add: high & 0x80 != 0,
            });
        }
        if high & 0xff41 == 0xfd00 && low & 0x1e80 == 0x1e00 {
            let width = if low & 0x100 != 0 { 8 } else { 4 };
            let displacement = (low & 0x7f) * width as u32;
            return Some(Self::GatherScatter {
                width,
                offsets: ((high >> 1) & 7) as usize,
                scaled: false,
                immediate: Some(offset_address(0, displacement, high & 0x80 != 0)),
            });
        }
        if high & 0xfe40 == 0xec00 && low & 0x1e00 == 0x1e00 && high & 0x120 != 0 {
            let size = (low >> 7) & 3;
            if size < 3 {
                let width = 1 << size;
                return Some(Self::Contiguous {
                    width,
                    lane_width: width,
                    offset: (low & 0x7f) * width as u32,
                    add: high & 0x80 != 0,
                });
            }
        }
        if high & 0xee00 != 0xec00 || low & 0x0e00 != 0x0e00 {
            return None;
        }
        if high & 0x100 == 0 && high & 0x80 != 0 && high & 0x20 == 0 && low & 0x1f20 == 0x0f00 {
            let width = match low & 0xf0 {
                0x00 => 1,
                0x10 => 2,
                0x40 => 4,
                0xd0 => 8,
                _ => return None,
            };
            return Some(Self::GatherScatter {
                width,
                offsets: ((low >> 1) & 7) as usize,
                scaled: low & 1 != 0,
                immediate: None,
            });
        }
        if high & 0x40 == 0 && high & 0x120 != 0 {
            let size = (low >> 7) & 3;
            if matches!(size, 1 | 2) && (high & 8 == 0 || size == 2) {
                let width = if high & 8 == 0 { 1 } else { 2 };
                return Some(Self::Contiguous {
                    width,
                    lane_width: 1 << size,
                    offset: (low & 0x7f) * width as u32,
                    add: high & 0x80 != 0,
                });
            }
        }
        None
    }
}

fn offset_address(base: u32, offset: u32, add: bool) -> u32 {
    if add {
        base.wrapping_add(offset)
    } else {
        base.wrapping_sub(offset)
    }
}

fn read_element(cpu: &Thumb, bus: &mut Bus, address: u32, width: usize, signed: bool) -> Result<u32, String> {
    match width {
        1 => cpu
            .data_read::<1>(bus, address)
            .map(|v| if signed { v as i8 as i32 as u32 } else { v }),
        2 => cpu
            .data_read::<2>(bus, address)
            .map(|v| if signed { v as i16 as i32 as u32 } else { v }),
        4 => cpu.data_read::<4>(bus, address),
        _ => unreachable!("vector bus beats are at most four bytes"),
    }
}

impl Thumb {
    pub(super) fn execute_vector_transfer(
        &mut self,
        transfer: VectorTransfer,
        high: u32,
        low: u32,
        r: &mut [u32; 32],
        bus: &mut Bus,
        output: &mut impl Write,
    ) -> Result<(), String> {
        let load = high & 0x10 != 0;
        let writeback = high & 0x20 != 0;
        let q = (low >> 13) as usize;
        let mut rn = (high & 15) as usize;
        if matches!(transfer, VectorTransfer::Contiguous { width, lane_width, .. } if width < lane_width) {
            rn &= 7;
        }
        if rn == 15 && !matches!(transfer, VectorTransfer::GatherScatter { immediate: Some(_), .. }) {
            return Err("MVE memory transfer cannot use PC as its base register".into());
        }
        self.fp_active = true;
        let base = r[rn];
        let predicate = self.vector_predicate(r[14]);
        let mut fp = self.fp;
        let mut updated_base = base;
        match transfer {
            VectorTransfer::Interleaved { count, beat, width } => {
                if q + count > 8 {
                    return Err("MVE structure transfer register list exceeds Q7".into());
                }
                let offsets = if count == 2 {
                    [[0, 4, 24, 28], [8, 12, 16, 20]][beat]
                } else {
                    [[0, 4, 40, 44], [8, 12, 48, 52], [16, 20, 56, 60], [24, 28, 32, 36]][beat]
                };
                let lane_mask = u32::MAX >> (32 - width * 8);
                for offset in offsets {
                    let address = base.wrapping_add(offset as u32);
                    let mut value = if load { self.data_read::<4>(bus, address)? } else { 0 };
                    for element in 0..4 / width {
                        let index = offset / width + element;
                        let register = q + index % count;
                        let byte = index / count * width;
                        let word = register * 4 + byte / 4;
                        let shift = byte % 4 * 8;
                        let memory_shift = element * width * 8;
                        if load {
                            let lane = (value >> memory_shift) & lane_mask;
                            fp[word] = (fp[word] & !(lane_mask << shift)) | (lane << shift);
                        } else {
                            let lane = (fp[word] >> shift) & lane_mask;
                            value |= lane << memory_shift;
                        }
                    }
                    if !load {
                        self.data_write(bus, address, 4, value, output)?;
                    }
                }
                updated_base = base.wrapping_add((16 * count) as u32);
            }
            VectorTransfer::Contiguous { width, lane_width, offset, add } => {
                updated_base = offset_address(base, offset, add);
                let address = if high & 0x100 != 0 { updated_base } else { base };
                let lane_mask = u32::MAX >> (32 - lane_width * 8);
                for lane in 0..16 / lane_width {
                    let address = address.wrapping_add((lane * width) as u32);
                    let byte = lane * lane_width;
                    let index = q * 4 + byte / 4;
                    let shift = byte % 4 * 8;
                    let active = predicate & (1 << byte) != 0;
                    if load {
                        let value = if active {
                            read_element(self, bus, address, width, high & 0x1000 == 0)?
                        } else { 0 };
                        fp[index] = (fp[index] & !(lane_mask << shift)) | ((value & lane_mask) << shift);
                    } else if active {
                        self.data_write(bus, address, width, fp[index] >> shift, output)?;
                    }
                }
                self.advance_vector_predicate();
            }
            VectorTransfer::GatherScatter {
                width,
                offsets,
                scaled,
                immediate,
            } => {
                let base = immediate.unwrap_or(base);
                let words = if width == 8 { 2 } else { 1 };
                for lane in (0..4).step_by(words) {
                    let offset = fp[offsets * 4 + lane];
                    let offset = if scaled {
                        offset.wrapping_mul(width as u32)
                    } else {
                        offset
                    };
                    for word in 0..words {
                        let address = base.wrapping_add(offset).wrapping_add(4 * word as u32);
                        let index = q * 4 + lane + word;
                        let active = predicate & (1 << ((lane + word) * 4)) != 0;
                        if load {
                            fp[index] = if active {
                                read_element(self, bus, address, width.min(4), high & 0x1000 == 0)?
                            } else {
                                0
                            };
                        } else if active {
                            self.data_write(bus, address, width.min(4), fp[index], output)?;
                        }
                    }
                    if writeback && immediate.is_some() {
                        fp[offsets * 4 + lane] = base.wrapping_add(offset);
                    }
                }
                self.advance_vector_predicate();
            }
            VectorTransfer::Fpscr { offset, add } => {
                let address = offset_address(base, offset, add);
                if load {
                    self.fpscr = self.data_read::<4>(bus, address)?;
                } else {
                    self.data_write(bus, address, 4, self.fpscr, output)?;
                }
            }
        }
        self.fp = fp;
        if writeback && !matches!(transfer, VectorTransfer::GatherScatter { immediate: Some(_), .. }) {
            r[rn] = updated_base;
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum BinaryOperation {
    HalfAdd,
    RoundHalfAdd,
    HalfSubtract,
    Maximum,
    Minimum,
    SaturatingAdd,
    SaturatingSubtract,
    And,
    BitClear,
    Or,
    OrNot,
    ExclusiveOr,
    Not,
    SaturatingAbsolute,
    SaturatingNegate,
    MultiplyFloat,
    FusedMultiplyAddFloat { subtract: bool },
    AddFloat { subtract: bool },
    MultiplyHigh,
    PredicateSelect,
    ReverseWithinDoubleword,
    WidenMultiply { top: bool },
    AddInteger { subtract: bool },
    MultiplyInteger,
    ModifiedImmediate { value: u32, combine: bool, invert: bool },
    VariableShift { rounding: bool },
    SaturatingDoubleMultiplyHigh { rounding: bool },
    ReduceInteger { accumulator: usize, minimum: bool },
    MultiplyAccumulate { accumulator: usize, accumulate: bool, exchange: bool },
    LongMultiplyAccumulate { low: usize, high: usize, accumulate: bool, exchange: bool, rounded_high: bool },
    ReduceFloat { accumulator: usize, minimum: bool, absolute: bool },
    ShiftRight { amount: u32 },
    IntegerToFloat { fractional_bits: u32 },
    ComplexMultiplyFloat { rotation: u32, accumulate: bool },
    ComplexAddFloat { rotate_270: bool },
    FloatSign { negate: bool },
    SaturatingVariableShift,
    IncrementingDuplicate { register: usize, increment: u32 },

    RoundFloat {
        mode: u32,
        exact: bool,
    },
    FloatToInteger {
        mode: u32,
        fractional_bits: u32,
    },
    NarrowShift {
        shift: u32,
        rounding: bool,
        top: bool,
    },
    Sum {
        accumulator: usize,
        accumulate: bool,
    },
    AbsoluteDifferenceAccumulate {
        accumulator: usize,
    },
    ShiftLeftCarry {
        accumulator: usize,
        shift: u32,
    },
    ComplexAdd {
        rotate_270: bool,
        halve: bool,
    },
}

pub(super) struct VectorArithmetic {
    operation: BinaryOperation,
    destination: usize,
    left: usize,
    right: usize,
    scalar: bool,
    unsigned: bool,
    bits: u32,
}

impl VectorArithmetic {
    pub(super) fn decode(high: u32, low: u32) -> Option<Self> {
        use BinaryOperation::*;
        let instruction = high << 16 | low;
        if instruction & 0xffc1_1f7e == 0xee01_0f6e && (high >> 4) & 3 != 3 {
            return Some(Self {
                operation: IncrementingDuplicate {
                    register: (high & 14) as usize,
                    increment: 1 << ((low & 1) | ((low >> 6) & 2)),
                },
                destination: (low >> 13) as usize,
                left: 0,
                right: 0,
                scalar: false,
                unsigned: true,
                bits: 8 << ((high >> 4) & 3),
            });
        }
        if instruction & 0xeff8_10d0 == 0xef80_0050 {
            let mode = (low >> 8) & 15;
            let invert = low & 0x20 != 0;
            if mode == 15 && invert {
                return None;
            }
            let byte = ((high & 0x1000) >> 5) | ((high & 7) << 4) | (low & 15);
            let value = match mode {
                0..=7 => byte << (8 * (mode / 2)),
                8 | 9 => byte | (byte << 16),
                10 | 11 => (byte << 8) | (byte << 24),
                12 => (byte << 8) | 0xff,
                13 => (byte << 16) | 0xffff,
                14 => byte * 0x0101_0101,
                _ => {
                    let exponent = if byte & 0x40 != 0 { 0x1f << 25 } else { 1 << 30 };
                    (byte & 0x80) << 24 | (byte & 0x3f) << 19 | exponent
                }
            };
            let destination = (low >> 13) as usize;
            return Some(Self {
                operation: ModifiedImmediate { value, combine: mode < 12 && mode & 1 != 0, invert: invert && mode != 14 },
                destination,
                left: destination,
                right: 0,
                scalar: false,
                unsigned: true,
                bits: 32,
            });
        }
        let size = (high >> 4) & 3;
        if size < 3 && instruction & 0xef81_0f51 == 0xee01_0e00 {
            return Some(Self {
                operation: WidenMultiply { top: low & 0x1000 != 0 },
                destination: (low >> 13) as usize,
                left: ((high >> 1) & 7) as usize,
                right: ((low >> 1) & 7) as usize,
                scalar: false,
                unsigned: high & 0x1000 != 0,
                bits: 8 << size,
            });
        }
        if size < 3 {
            let binary = match instruction & 0xef81_1f51 {
                0xef00_0840 => Some((AddInteger { subtract: high & 0x1000 != 0 }, false)),
                _ if !matches!(low & 15, 13 | 15) => match instruction & 0xff81_1f70 {
                    0xee01_0f40 | 0xee01_1f40 => Some((AddInteger { subtract: low & 0x1000 != 0 }, true)),
                    0xee01_1e60 => Some((MultiplyInteger, true)),
                    _ => None,
                },
                _ => None,
            };
            if let Some((operation, scalar)) = binary {
                return Some(Self {
                    operation,
                    destination: (low >> 13) as usize,
                    left: ((high >> 1) & 7) as usize,
                    right: if scalar { (low & 15) as usize } else { ((low >> 1) & 7) as usize },
                    scalar,
                    unsigned: true,
                    bits: 8 << size,
                });
            }
        }
        if high & 0x3f >= 8 && instruction & 0xefc0_1ff1 == 0xef80_0050 {
            let immediate = high & 0x3f;
            let bits = 1 << immediate.ilog2();
            return Some(Self {
                operation: ShiftRight { amount: 2 * bits - immediate },
                destination: (low >> 13) as usize,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned: high & 0x1000 != 0,
                bits,
            });
        }
        if instruction & 0xffff_1e71 == 0xffbb_0640 {
            return Some(Self {
                operation: if low & 0x100 == 0 { IntegerToFloat { fractional_bits: 0 } } else { FloatToInteger { mode: 3, fractional_bits: 0 } },
                destination: (low >> 13) as usize,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned: low & 0x80 != 0,
                bits: 32,
            });
        }
        if instruction & 0xfffd_0f71 == 0xeeec_0f00 && !matches!(low >> 12, 13 | 15) {
            return Some(Self {
                operation: ReduceFloat {
                    accumulator: (low >> 12) as usize,
                    minimum: low & 0x80 != 0,
                    absolute: high & 2 == 0,
                },
                destination: 0,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned: true,
                bits: 32,
            });
        }
        if high & 0x3f >= 32 && instruction & 0xefc0_1ed1 == 0xef80_0e50 {
            let fractional_bits = 64 - (high & 0x3f);
            return Some(Self {
                operation: if low & 0x100 == 0 {
                    IntegerToFloat { fractional_bits }
                } else {
                    FloatToInteger { mode: 3, fractional_bits }
                },
                destination: (low >> 13) as usize,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned: high & 0x1000 != 0,
                bits: 32,
            });
        }
        let reduction_size = (high >> 2) & 3;
        if reduction_size < 3 && instruction & 0xeff3_0f71 == 0xeee2_0f00
            && !matches!(low >> 12, 13 | 15)
        {
            return Some(Self {
                operation: ReduceInteger { accumulator: (low >> 12) as usize, minimum: low & 0x80 != 0 },
                destination: 0,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned: high & 0x1000 != 0,
                bits: 8 << reduction_size,
            });
        }
        if instruction & 0xeff0_0ed1 == 0xeef0_0e00
            && !(high & 1 != 0 && low & 0x100 != 0)
            && (high & 0x1000 == 0 || low & 0x1000 == 0)
        {
            let bits = if low & 0x100 != 0 { 8 } else if high & 1 == 0 { 16 } else { 32 };
            return Some(Self {
                operation: MultiplyAccumulate {
                    accumulator: ((low >> 13) * 2) as usize,
                    accumulate: low & 0x20 != 0,
                    exchange: low & 0x1000 != 0,
                },
                destination: 0,
                left: ((high >> 1) & 7) as usize,
                right: ((low >> 1) & 7) as usize,
                scalar: false,
                unsigned: high & 0x1000 != 0,
                bits,
            });
        }
        let acc_high = ((high >> 4) & 7) * 2 + 1;
        let rounded_high = instruction & 0xef81_0fd1 == 0xee80_0f00;
        if acc_high < 13 && (rounded_high || instruction & 0xef80_0fd1 == 0xee80_0e00)
            && (high & 0x1000 == 0 || low & 0x1000 == 0)
        {
            return Some(Self {
                operation: LongMultiplyAccumulate {
                    low: ((low >> 13) * 2) as usize,
                    high: acc_high as usize,
                    accumulate: low & 0x20 != 0,
                    exchange: low & 0x1000 != 0,
                    rounded_high,
                },
                destination: 0,
                left: ((high >> 1) & 7) as usize,
                right: ((low >> 1) & 7) as usize,
                scalar: false,
                unsigned: high & 0x1000 != 0,
                bits: if rounded_high || high & 1 != 0 { 32 } else { 16 },
            });
        }
        if size < 3 {
            let operation = match instruction & 0xef81_1f51 {
                0xef00_0440 => Some(VariableShift { rounding: false }),
                0xef00_0540 => Some(VariableShift { rounding: true }),
                0xef00_0950 if high & 0x1000 == 0 => Some(MultiplyInteger),
                0xef00_0b40 => Some(SaturatingDoubleMultiplyHigh { rounding: high & 0x1000 != 0 }),
                _ => None,
            };
            if let Some(operation) = operation {
                let first = ((high >> 1) & 7) as usize;
                let second = ((low >> 1) & 7) as usize;
                let (left, right) = if matches!(operation, VariableShift { .. }) {
                    (second, first)
                } else {
                    (first, second)
                };
                return Some(Self {
                    operation,
                    destination: (low >> 13) as usize,
                    left,
                    right,
                    scalar: false,
                    unsigned: matches!(operation, VariableShift { .. }) && high & 0x1000 != 0,
                    bits: 8 << size,
                });
            }
            if instruction & 0xef81_1ff0 == 0xee01_0e60 && !matches!(low & 15, 13 | 15) {
                return Some(Self {
                    operation: SaturatingDoubleMultiplyHigh { rounding: high & 0x1000 != 0 },
                    destination: (low >> 13) as usize,
                    left: ((high >> 1) & 7) as usize,
                    right: (low & 15) as usize,
                    scalar: true,
                    unsigned: false,
                    bits: 8 << size,
                });
            }
        }
        let reverse_size = (high >> 2) & 3;
        if reverse_size < 3 && instruction & 0xfff3_1ff1 == 0xffb0_0040 {
            return Some(Self {
                operation: ReverseWithinDoubleword,
                destination: (low >> 13) as usize,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned: true,
                bits: 8 << reverse_size,
            });
        }
        if instruction & 0xfff1_1ff1 == 0xfe31_0f01 {
            return Some(Self {
                operation: PredicateSelect,
                destination: (low >> 13) as usize,
                left: ((high >> 1) & 7) as usize,
                right: ((low >> 1) & 7) as usize,
                scalar: false,
                unsigned: true,
                bits: 8,
            });
        }
        let float = match instruction & 0xfff1_1ff1 {
            0xff00_0d50 => Some((MultiplyFloat, false)),
            0xef00_0c50 | 0xef20_0c50 => Some((FusedMultiplyAddFloat { subtract: high & 0x20 != 0 }, false)),
            0xef00_0d40 | 0xef20_0d40 => Some((AddFloat { subtract: high & 0x20 != 0 }, false)),
            0xee21_0e01 | 0xfe21_0e01 => Some((MultiplyHigh, false)),
            _ if instruction & 0xfff1_1ff0 == 0xee31_0e40 && !matches!(low & 15, 13 | 15) =>
                Some((FusedMultiplyAddFloat { subtract: false }, true)),
            _ if instruction & 0xfff1_0ff0 == 0xee30_0f40 && !matches!(low & 15, 13 | 15) =>
                Some((AddFloat { subtract: low & 0x1000 != 0 }, true)),
            _ if instruction & 0xfff1_0ff0 == 0xfe30_0e00 =>
                Some((ComplexMultiplyFloat { rotation: (low & 1) | ((low >> 11) & 2), accumulate: false }, false)),
            _ if instruction & 0xfe71_1ff1 == 0xfc30_0840 =>
                Some((ComplexMultiplyFloat { rotation: (high >> 7) & 3, accumulate: true }, false)),
            _ if instruction & 0xfef1_1ff1 == 0xfc90_0840 =>
                Some((ComplexAddFloat { rotate_270: high & 0x100 != 0 }, false)),
            _ if instruction & 0xffff_1f71 == 0xffb9_0740 =>
                Some((FloatSign { negate: low & 0x80 != 0 }, false)),
            _ if instruction & 0xefff_1ff0 == 0xee39_1ee0 && !matches!(low & 15, 13 | 15) =>
                Some((SaturatingVariableShift, true)),
            _ if instruction & 0xfff1_1ff0 == 0xee31_0e60 && !matches!(low & 15, 13 | 15) =>
                Some((MultiplyFloat, true)),
            _ => None,
        };
        if let Some((operation, scalar)) = float {
            return Some(Self {
                operation,
                destination: (low >> 13) as usize,
                left: match operation {
                    FloatSign { .. } => ((low >> 1) & 7) as usize,
                    SaturatingVariableShift => (low >> 13) as usize,
                    _ => ((high >> 1) & 7) as usize,
                },
                right: if scalar { (low & 15) as usize } else { ((low >> 1) & 7) as usize },
                scalar,
                unsigned: !matches!(operation, MultiplyHigh | SaturatingVariableShift) || high & 0x1000 != 0,
                bits: 32,
            });
        }
        if instruction & 0xffa0_1ff0 == 0xeea0_0fc0 {
            let accumulator = (low & 15) as usize;
            if high & 0x40 != 0 || matches!(accumulator, 13 | 15) {
                return None;
            }
            let destination = (low >> 13) as usize;
            return Some(Self {
                operation: ShiftLeftCarry {
                    accumulator,
                    shift: ((high & 31) + 31) % 32 + 1,
                },
                destination,
                left: destination,
                right: destination,
                scalar: false,
                unsigned: true,
                bits: 32,
            });
        }
        if instruction & 0xeff3_1fd1 == 0xeef1_0f00 {
            let size = (high >> 2) & 3;
            if size == 3 {
                return None;
            }
            return Some(Self {
                operation: Sum {
                    accumulator: ((low >> 12) & 14) as usize,
                    accumulate: low & 0x20 != 0,
                },
                destination: 0,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned: high & 0x1000 != 0,
                bits: 8 << size,
            });
        }
        if instruction & 0xefc1_0f51 == 0xee80_0f01 {
            let accumulator = (low >> 12) as usize;
            let size = (high >> 4) & 3;
            if size == 3 || low & 0xa0 != 0 || matches!(accumulator, 13 | 15) {
                return None;
            }
            return Some(Self {
                operation: AbsoluteDifferenceAccumulate { accumulator },
                destination: 0,
                left: ((high >> 1) & 7) as usize,
                right: ((low >> 1) & 7) as usize,
                scalar: false,
                unsigned: high & 0x1000 != 0,
                bits: 8 << size,
            });
        }
        if instruction & 0xefa0_0fd1 == 0xee80_0fc1 {
            let immediate = high & 31;
            let width = match immediate {
                8..=15 => 8,
                16..=31 => 16,
                _ => return None,
            };
            if high & 0x40 != 0 || low & 0x20 != 0 {
                return None;
            }
            return Some(Self {
                operation: NarrowShift {
                    shift: 2 * width - immediate,
                    rounding: high & 0x1000 != 0,
                    top: low & 0x1000 != 0,
                },
                destination: (low >> 13) as usize,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned: true,
                bits: 2 * width,
            });
        }
        let float_op = match instruction & 0xffb3_1c51 {
            0xffb2_0440 => {
                let op = (low >> 7) & 7;
                let mode = match op {
                    0 | 1 => 0,
                    2 => 4,
                    3 => 3,
                    5 => 2,
                    7 => 1,
                    _ => return None,
                };
                Some((
                    RoundFloat {
                        mode,
                        exact: op == 1,
                    },
                    false,
                ))
            }
            0xffb3_0040 => {
                let mode = [4, 0, 1, 2][((low >> 8) & 3) as usize];
                Some((FloatToInteger { mode, fractional_bits: 0 }, low & 0x80 != 0))
            }
            _ => None,
        };
        if let Some((operation, unsigned)) = float_op {
            if (high >> 2) & 3 != 2 || high & 0x40 != 0 || low & 0x20 != 0 {
                return None;
            }
            return Some(Self {
                operation,
                destination: (low >> 13) as usize,
                left: ((low >> 1) & 7) as usize,
                right: 0,
                scalar: false,
                unsigned,
                bits: 32,
            });
        }
        let unary = match instruction & 0xffb3_1fd1 {
            0xffb0_0740 => Some(SaturatingAbsolute),
            0xffb0_07c0 => Some(SaturatingNegate),
            _ => None,
        };
        if let Some(operation) = unary {
            let size = (high >> 2) & 3;
            if size == 3 || high & 0x40 != 0 || low & 0x20 != 0 {
                return None;
            }
            let source = ((low >> 1) & 7) as usize;
            return Some(Self {
                operation,
                destination: (low >> 13) as usize,
                left: source,
                right: source,
                scalar: false,
                unsigned: false,
                bits: 8 << size,
            });
        }
        let logic = match instruction & 0xffb1_1f51 {
            0xef00_0150 => Some(And),
            0xef10_0150 => Some(BitClear),
            0xef20_0150 => Some(Or),
            0xef30_0150 => Some(OrNot),
            0xff00_0150 => Some(ExclusiveOr),
            _ if instruction & 0xffbf_1fd1 == 0xffb0_05c0 => Some(Not),
            _ => None,
        };
        if let Some(operation) = logic {
            if high & 0x40 != 0 || low & 0x20 != 0 {
                return None;
            }
            let source = ((low >> 1) & 7) as usize;
            return Some(Self {
                operation,
                destination: (low >> 13) as usize,
                left: if matches!(operation, Not) {
                    source
                } else {
                    ((high >> 1) & 7) as usize
                },
                right: source,
                scalar: false,
                unsigned: true,
                bits: 8,
            });
        }
        let (operation, scalar, unsigned) = match instruction & 0xef81_1f51 {
            0xef00_0040 => (HalfAdd, false, high & 0x1000 != 0),
            0xef00_0140 => (RoundHalfAdd, false, high & 0x1000 != 0),
            0xef00_0240 => (HalfSubtract, false, high & 0x1000 != 0),
            0xef00_0640 => (Maximum, false, high & 0x1000 != 0),
            0xef00_0650 => (Minimum, false, high & 0x1000 != 0),
            0xef00_0050 => (SaturatingAdd, false, high & 0x1000 != 0),
            0xef00_0250 => (SaturatingSubtract, false, high & 0x1000 != 0),
            0xee00_0f00 | 0xee00_1f00 => (
                ComplexAdd {
                    rotate_270: low & 0x1000 != 0,
                    halve: high & 0x1000 == 0,
                },
                false,
                false,
            ),
            _ => {
                let operation = match instruction & 0xef81_1f70 {
                    0xee00_0f40 => HalfAdd,
                    0xee00_1f40 => HalfSubtract,
                    0xee00_0f60 => SaturatingAdd,
                    0xee00_1f60 => SaturatingSubtract,
                    _ => return None,
                };
                (operation, true, high & 0x1000 != 0)
            }
        };
        let size = (high >> 4) & 3;
        if size == 3 || high & 0x40 != 0 || low & 0x80 != 0 || !scalar && low & 0x20 != 0 {
            return None;
        }
        Some(Self {
            operation,
            destination: (low >> 13) as usize,
            left: ((high >> 1) & 7) as usize,
            right: if scalar {
                (low & 15) as usize
            } else {
                ((low >> 1) & 7) as usize
            },
            scalar,
            unsigned,
            bits: 8 << size,
        })
    }
}

impl Thumb {
    pub(super) fn execute_vector_arithmetic(
        &mut self,
        inst: VectorArithmetic,
        registers: &mut [u32; 32],
    ) {
        use BinaryOperation::*;
        let left = self.vector(inst.left);
        let right = if inst.scalar {
            0
        } else {
            self.vector(inst.right)
        };
        let predicate = self.vector_predicate(registers[14]);
        let limit = 1i64 << inst.bits;
        let mask = (limit - 1) as u128;
        let lane = |value: u128| {
            let value = (value & mask) as i64;
            if !inst.unsigned && value >= limit / 2 {
                value - limit
            } else {
                value
            }
        };
        let (minimum, maximum) = if inst.unsigned {
            (0, limit - 1)
        } else {
            (-limit / 2, limit / 2 - 1)
        };
        if let ReduceInteger { accumulator, minimum } = inst.operation {
            let mut current = lane(u128::from(registers[accumulator]));
            for shift in (0..128).step_by(inst.bits as usize) {
                if predicate & (1 << (shift / 8)) != 0 {
                    let value = lane(left >> shift);
                    current = if minimum { current.min(value) } else { current.max(value) };
                }
            }
            registers[accumulator] = current as u32;
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        if let MultiplyAccumulate { accumulator, accumulate, exchange } = inst.operation {
            let mut result = if accumulate { registers[accumulator] } else { 0 };
            for shift in (0..128).step_by(inst.bits as usize) {
                if predicate & (1 << (shift / 8)) != 0 {
                    let left_shift = if exchange { shift ^ inst.bits } else { shift };
                    let product = (lane(left >> left_shift) as u32).wrapping_mul(lane(right >> shift) as u32);
                    result = result.wrapping_add(product);
                }
            }
            registers[accumulator] = result;
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        if let LongMultiplyAccumulate { low, high, accumulate, exchange, rounded_high } = inst.operation {
            let mut result = if accumulate {
                u64::from(registers[low]) | u64::from(registers[high]) << 32
            } else { 0 };
            for shift in (0..128).step_by(inst.bits as usize) {
                if predicate & (1 << (shift / 8)) != 0 {
                    let left_shift = if exchange { shift ^ inst.bits } else { shift };
                    let product = i128::from(lane(left >> left_shift)) * i128::from(lane(right >> shift));
                    let value = if rounded_high { (product + 128) >> 8 } else { product };
                    result = result.wrapping_add(value as u64);
                }
            }
            registers[low] = result as u32;
            registers[high] = (result >> 32) as u32;
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        if let ReduceFloat { accumulator, minimum, absolute } = inst.operation {
            let mut current = registers[accumulator];
            for shift in (0..128).step_by(32) {
                if predicate & (1 << (shift / 8)) == 0 {
                    continue;
                }
                let mut value = (left >> shift) as u32;
                for bits in [&mut current, &mut value] {
                    if *bits & 0x7fc0_0000 == 0x7f80_0000 && *bits & 0x003f_ffff != 0 {
                        *bits |= 1 << 22;
                        self.fpscr |= 1;
                    }
                }
                if absolute {
                    value &= 0x7fff_ffff;
                }
                current = self.fp_minmax_bits(u64::from(current), u64::from(value), false, minimum) as u32;
            }
            registers[accumulator] = current;
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        if let Sum {
            accumulator,
            accumulate,
        } = inst.operation
        {
            let mut sum = if accumulate {
                registers[accumulator]
            } else {
                0
            };
            for shift in (0..128).step_by(inst.bits as usize) {
                if predicate & (1 << (shift / 8)) != 0 {
                    sum = sum.wrapping_add(lane(left >> shift) as u32);
                }
            }
            registers[accumulator] = sum;
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        if let AbsoluteDifferenceAccumulate { accumulator } = inst.operation {
            for shift in (0..128).step_by(inst.bits as usize) {
                if predicate & (1 << (shift / 8)) == 0 {
                    continue;
                }
                let difference = lane(left >> shift).abs_diff(lane(right >> shift)) as u32;
                registers[accumulator] = registers[accumulator].wrapping_add(difference);
            }
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        if let ShiftLeftCarry { accumulator, shift } = inst.operation {
            let mask = (1u64 << shift) - 1;
            let mut carry = u64::from(registers[accumulator]);
            let mut result = 0;
            for word in 0..4 {
                let previous = u64::from(self.fp[inst.destination * 4 + word]);
                let value = ((previous << shift) | (carry & mask)) as u32;
                result |= u128::from(value) << (word * 32);
                if predicate & (1 << (word * 4)) != 0 {
                    carry = previous >> (32 - shift);
                }
            }
            self.write_vector(inst.destination, result, predicate);
            registers[accumulator] = carry as u32;
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        let mut result = 0u128;
        if let WidenMultiply { top } = inst.operation {
            let width = inst.bits * 2;
            let wide_mask = (1u128 << width) - 1;
            for shift in (0..128).step_by(width as usize) {
                let source = shift + u32::from(top) * inst.bits;
                let value = i128::from(lane(left >> source)) * i128::from(lane(right >> source));
                result |= (value as u128 & wide_mask) << shift;
            }
            self.write_vector(inst.destination, result, predicate);
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        if let IncrementingDuplicate { register, increment } = inst.operation {
            let mut value = registers[register];
            for shift in (0..128).step_by(inst.bits as usize) {
                result |= (u128::from(value) & mask) << shift;
                value = value.wrapping_add(increment);
            }
            self.write_vector(inst.destination, result, predicate);
            registers[register] = value;
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        if let NarrowShift {
            shift,
            rounding,
            top,
        } = inst.operation
        {
            let lane_width = inst.bits / 2;
            let lane_mask = (1u128 << lane_width) - 1;
            let mut write = 0;
            for source in (0..128).step_by(inst.bits as usize) {
                let bias = if rounding { 1 << (shift - 1) } else { 0 };
                let value = ((left >> source) & mask) + bias;
                let destination = source + u32::from(top) * lane_width;
                result |= ((value >> shift) & lane_mask) << destination;
                write |= ((1 << (lane_width / 8)) - 1) << (destination / 8);
            }
            self.write_vector(inst.destination, result, predicate & write);
            self.advance_vector_predicate();
            self.fp_active = true;
            return;
        }
        let mut saturated = false;
        for shift in (0..128).step_by(inst.bits as usize) {
            let lane_active = predicate & (1 << (shift / 8)) != 0;
            let a = lane(left >> shift);
            let b = lane(if inst.scalar {
                registers[inst.right].into()
            } else {
                right >> shift
            });
            let value = match inst.operation {
                ShiftRight { amount } => a >> amount,
                IntegerToFloat { fractional_bits } => {
                    let exact = a as f64 / (1u64 << fractional_bits) as f64;
                    let nearest = exact as f32;
                    let value = match (self.fpscr >> 22) & 3 {
                        1 if f64::from(nearest) < exact => nearest.next_up(),
                        2 if f64::from(nearest) > exact => nearest.next_down(),
                        3 if a < 0 && f64::from(nearest) < exact => nearest.next_up(),
                        3 if a > 0 && f64::from(nearest) > exact => nearest.next_down(),
                        _ => nearest,
                    };
                    if lane_active && f64::from(value) != exact {
                        self.fpscr |= 1 << 4;
                    }
                    i64::from(value.to_bits())
                }
                ModifiedImmediate { value, combine, invert } => {
                    let value = match (combine, invert) {
                        (false, false) => value,
                        (false, true) => !value,
                        (true, false) => a as u32 | value,
                        (true, true) => a as u32 & !value,
                    };
                    i64::from(value)
                }
                MultiplyInteger => a.wrapping_mul(b),
                VariableShift { rounding } => {
                    let amount = b as i8;
                    if amount >= 0 {
                        if amount as u32 >= inst.bits { 0 } else { a << amount }
                    } else {
                        let distance = u32::from(amount.unsigned_abs());
                        if rounding && distance <= inst.bits {
                            ((i128::from(a) + (1i128 << (distance - 1))) >> distance) as i64
                        } else if rounding {
                            0
                        } else {
                            a >> distance.min(63)
                        }
                    }
                }
                SaturatingDoubleMultiplyHigh { rounding } => {
                    let product = i128::from(a) * i128::from(b) * 2;
                    let bias = if rounding { 1i128 << (inst.bits - 1) } else { 0 };
                    let value = ((product + bias) >> inst.bits) as i64;
                    let clamped = value.clamp(minimum, maximum);
                    saturated |= lane_active && clamped != value;
                    clamped
                }
                AddInteger { subtract } => if subtract { a - b } else { a + b },
                PredicateSelect => if self.vpr & (1 << (shift / 8)) != 0 { a } else { b },
                ReverseWithinDoubleword => lane(left >> (shift ^ (64 - inst.bits))),
                WidenMultiply { .. } => unreachable!(),
                HalfAdd => (a + b) >> 1,
                RoundHalfAdd => (a + b + 1) >> 1,
                HalfSubtract => (a - b) >> 1,
                And => a & b,
                BitClear => a & !b,
                Or => a | b,
                OrNot => a | !b,
                ExclusiveOr => a ^ b,
                Not => !a,
                NarrowShift { .. } => unreachable!(),
                AddFloat { subtract } => {
                    let (a, b) = (f32::from_bits(a as u32), f32::from_bits(b as u32));
                    i64::from((if subtract { a - b } else { a + b }).to_bits())
                }
                MultiplyHigh => ((i128::from(a) * i128::from(b)) >> 32) as i64,
                ComplexMultiplyFloat { rotation, accumulate } => {
                    let pair = shift & !63;
                    let imaginary_lane = shift & 32 != 0;
                    let (a_lane, b_lane, negate) = match rotation {
                        0 => (0, imaginary_lane, false),
                        1 => (32, !imaginary_lane, !imaginary_lane),
                        2 => (0, imaginary_lane, true),
                        _ => (32, !imaginary_lane, imaginary_lane),
                    };
                    let a = f32::from_bits((left >> (pair + a_lane)) as u32);
                    let b = f32::from_bits((right >> (pair + 32 * u32::from(b_lane))) as u32);
                    let a = if negate { -a } else { a };
                    let value = if accumulate {
                        a.mul_add(b, f32::from_bits((self.vector(inst.destination) >> shift) as u32))
                    } else {
                        a * b
                    };
                    i64::from(value.to_bits())
                }
                ComplexAddFloat { rotate_270 } => {
                    let a = f32::from_bits(a as u32);
                    let b = f32::from_bits((right >> (shift ^ 32)) as u32);
                    i64::from((if (shift & 32 == 0) != rotate_270 { a - b } else { a + b }).to_bits())
                }
                FloatSign { negate } => {
                    if negate { a ^ 0x8000_0000 } else { a & 0x7fff_ffff }
                }
                SaturatingVariableShift => {
                    let shift = b as i8;
                    if shift < 0 {
                        a >> shift.unsigned_abs().min(63)
                    } else {
                        let value = i128::from(a) << (shift as u32).min(32);
                        let clamped = value.clamp(i128::from(minimum), i128::from(maximum));
                        saturated |= lane_active && value != clamped;
                        clamped as i64
                    }
                }
                MultiplyFloat => i64::from((f32::from_bits(a as u32) * f32::from_bits(b as u32)).to_bits()),
                FusedMultiplyAddFloat { subtract } => {
                    let accumulator = f32::from_bits((self.vector(inst.destination) >> shift) as u32);
                    let a = f32::from_bits(a as u32);
                    let a = if subtract { -a } else { a };
                    i64::from(a.mul_add(f32::from_bits(b as u32), accumulator).to_bits())
                }
                RoundFloat { mode, exact } => {
                    let input = f32::from_bits(a as u32);
                    let mode = if exact { (self.fpscr >> 22) & 3 } else { mode };
                    let output = Self::round_fp_value(f64::from(input), mode) as f32;
                    if lane_active && exact && input.is_finite() && input != output {
                        self.fpscr |= 1 << 4;
                    }
                    i64::from(output.to_bits())
                }
                FloatToInteger { mode, fractional_bits } => {
                    let input = f64::from(f32::from_bits(a as u32)) * (1u64 << fractional_bits) as f64;
                    let rounded = Self::round_fp_value(input, mode);
                    let (lower, upper) = if inst.unsigned {
                        (0.0, f64::from(u32::MAX))
                    } else {
                        (f64::from(i32::MIN), f64::from(i32::MAX))
                    };
                    if lane_active {
                        if rounded.is_nan() || rounded < lower || rounded > upper {
                            self.fpscr |= 1;
                        } else if input != rounded {
                            self.fpscr |= 1 << 4;
                        }
                    }
                    if inst.unsigned {
                        i64::from(rounded as u32)
                    } else {
                        i64::from(rounded as i32)
                    }
                }
                Sum { .. } | AbsoluteDifferenceAccumulate { .. } | ShiftLeftCarry { .. } | IncrementingDuplicate { .. } | ReduceFloat { .. } | ReduceInteger { .. } | LongMultiplyAccumulate { .. } | MultiplyAccumulate { .. } => {
                    unreachable!()
                }
                SaturatingAbsolute | SaturatingNegate => {
                    let value = if matches!(inst.operation, SaturatingAbsolute) {
                        a.abs()
                    } else {
                        -a
                    };
                    saturated |= lane_active && value > maximum;
                    value.min(maximum)
                }
                ComplexAdd { rotate_270, halve } => {
                    let lane_index = shift / inst.bits;
                    let alternate_shift = (lane_index ^ 1) * inst.bits;
                    let alternate = lane(right >> alternate_shift);
                    let subtract = (lane_index & 1 == 0) != rotate_270;
                    let value = if subtract {
                        a - alternate
                    } else {
                        a + alternate
                    };
                    value >> u32::from(halve)
                }
                Maximum => a.max(b),
                Minimum => a.min(b),
                SaturatingAdd | SaturatingSubtract => {
                    let value = if matches!(inst.operation, SaturatingAdd) {
                        a + b
                    } else {
                        a - b
                    };
                    let clamped = value.clamp(minimum, maximum);
                    saturated |= lane_active && clamped != value;
                    clamped
                }
            };
            result |= (value as u128 & mask) << shift;
        }
        self.write_vector(inst.destination, result, predicate);
        self.advance_vector_predicate();
        if saturated {
            self.fpscr |= 1 << 27;
        }
        self.fp_active = true;
    }
}

pub(super) enum PredicateInstruction {
    Count { source: usize, size: u32 },
    Compare {
        left: usize,
        right: usize,
        scalar: bool,
        floating: bool,
        bits: u32,
        comparison: u32,
        block_mask: u32,
    },
    Start(u32),
    Duplicate {
        destination: usize,
        source: usize,
        bits: u32,
    },
}

impl PredicateInstruction {
    pub(super) fn decode(high: u32, low: u32) -> Option<Self> {
        if high & 0xffc0 == 0xf000 && low == 0xe801 && !matches!(high & 15, 13 | 15) {
            return Some(Self::Count { source: (high & 15) as usize, size: (high >> 4) & 3 });
        }
        let instruction = high << 16 | low;
        let block_mask = (low >> 13) | ((high & 0x40) >> 3);
        if instruction & 0xffb1_0f5f == 0xfe31_0f4d && block_mask != 0 {
            return Some(Self::Start(block_mask));
        }
        if instruction & 0xffb1_0f50 == 0xeea0_0b10 {
            let size = ((high >> 5) & 2) | ((low >> 5) & 1);
            let source = (low >> 12) as usize;
            if size == 3 || low & 0x80 != 0 || matches!(source, 13 | 15) {
                return None;
            }
            return Some(Self::Duplicate {
                destination: ((high >> 1) & 7) as usize,
                source,
                bits: match size {
                    0 => 32,
                    1 => 16,
                    _ => 8,
                },
            });
        }
        let (floating, scalar) = match instruction & 0xff81_0f50 {
            0xfe01_0f00 if (high >> 4) & 3 != 3 => (false, false),
            0xfe01_0f40 if (high >> 4) & 3 != 3 => (false, true),
            _ => match instruction & 0xefb1_0f50 {
                0xee31_0f00 if low & 0x1001 != 1 => (true, false),
                0xee31_0f40 if low & 15 != 13 => (true, true),
                _ => return None,
            },
        };
        if !scalar && low & 0x20 != 0 {
            return None;
        }
        let end = if scalar { (low >> 5) & 1 } else { low & 1 };
        let b = (low >> 12) & 1;
        let c = (low >> 7) & 1;
        let comparison = if floating {
            b | (end << 1) | (c << 2)
        } else {
            c | (b << 1) | (end << 2)
        };
        Some(Self::Compare {
            left: ((high >> 1) & 7) as usize,
            right: if scalar {
                (low & 15) as usize
            } else {
                ((low >> 1) & 7) as usize
            },
            scalar,
            floating,
            bits: if floating {
                32 >> ((high >> 12) & 1)
            } else {
                8 << ((high >> 4) & 3)
            },
            comparison,
            block_mask,
        })
    }
}

impl Thumb {
    fn vector(&self, index: usize) -> u128 {
        self.fp[index * 4..index * 4 + 4]
            .iter()
            .enumerate()
            .fold(0, |vector, (word, value)| {
                vector | (u128::from(*value) << (word * 32))
            })
    }

    fn write_vector(&mut self, index: usize, value: u128, predicate: u16) {
        let byte_mask = u128::from_le_bytes(std::array::from_fn(|byte| {
            if predicate & (1 << byte) != 0 {
                0xff
            } else {
                0
            }
        }));
        let combined = (self.vector(index) & !byte_mask) | (value & byte_mask);
        for (word, slot) in self.fp[index * 4..index * 4 + 4].iter_mut().enumerate() {
            *slot = (combined >> (word * 32)) as u32;
        }
    }

    fn vector_predicate(&self, link_register: u32) -> u16 {
        let mut predicate = self.vpr as u16;
        if self.vpr & 0x000f_0000 == 0 {
            predicate |= 0x00ff;
        }
        if self.vpr & 0x00f0_0000 == 0 {
            predicate |= 0xff00;
        }
        let tail_size = (self.fpscr >> 16) & 7;
        if tail_size < 4 && link_register < (16 >> tail_size) {
            predicate &= ((1u32 << (link_register << tail_size)) - 1) as u16;
        }
        predicate
    }

    fn advance_vector_predicate(&mut self) {
        let low = (self.vpr >> 16) & 15;
        let high = (self.vpr >> 20) & 15;
        if low > 8 {
            self.vpr ^= 0x00ff;
        }
        if high > 8 {
            self.vpr ^= 0xff00;
        }
        self.vpr =
            (self.vpr & !0x00ff_0000) | ((low << 17) & 0x000f_0000) | ((high << 21) & 0x00f0_0000);
    }

    pub(super) fn execute_vector_predicate(
        &mut self,
        inst: PredicateInstruction,
        registers: &[u32; 32],
    ) {
        let predicate = self.vector_predicate(registers[14]);
        match inst {
            PredicateInstruction::Count { source, size } => {
                let count = registers[source].min(16 >> size) << size;
                let active = ((1u32 << count) - 1) as u16;
                self.vpr = (self.vpr & !0xffff) | u32::from(active & predicate);
                self.advance_vector_predicate();
            }
            PredicateInstruction::Start(mask) => {
                self.vpr = (self.vpr & !0x00ff_0000) | (mask << 16) | (mask << 20);
            }
            PredicateInstruction::Duplicate {
                destination,
                source,
                bits,
            } => {
                let lane = u128::from(registers[source]) & ((1u128 << bits) - 1);
                let mut value = 0;
                for shift in (0..128).step_by(bits as usize) {
                    value |= lane << shift;
                }
                self.write_vector(destination, value, predicate);
                self.advance_vector_predicate();
            }
            PredicateInstruction::Compare {
                left,
                right,
                scalar,
                floating,
                bits,
                comparison,
                block_mask,
            } => {
                let lhs = self.vector(left);
                let rhs = if scalar {
                    if right == 15 {
                        0
                    } else {
                        u128::from(registers[right])
                    }
                } else {
                    self.vector(right)
                };
                let mask = (1u128 << bits) - 1;
                let mut active = 0;
                for shift in (0..128).step_by(bits as usize) {
                    let a = ((lhs >> shift) & mask) as u32;
                    let b = ((rhs >> if scalar { 0 } else { shift }) & mask) as u32;
                    let selected = if floating {
                        fp_predicate(a, b, bits, comparison)
                    } else {
                        let signed_a = ((a << (32 - bits)) as i32) >> (32 - bits);
                        let signed_b = ((b << (32 - bits)) as i32) >> (32 - bits);
                        match comparison {
                            0 => a == b,
                            1 => a != b,
                            2 => signed_a >= signed_b,
                            3 => signed_a < signed_b,
                            4 => a >= b,
                            5 => a > b,
                            6 => signed_a > signed_b,
                            7 => signed_a <= signed_b,
                            _ => unreachable!(),
                        }
                    };
                    if selected {
                        active |= ((1u16 << (bits / 8)) - 1) << (shift / 8);
                    }
                }
                self.vpr = (self.vpr & !0xffff) | u32::from(active & predicate);
                if block_mask == 0 {
                    self.advance_vector_predicate();
                } else {
                    self.vpr = (self.vpr & !0x00ff_0000) | (block_mask << 16) | (block_mask << 20);
                }
            }
        }
        self.fp_active = true;
    }
}

fn fp_predicate(a: u32, b: u32, bits: u32, comparison: u32) -> bool {
    let decode = |value: u32| {
        if bits == 32 {
            return f32::from_bits(value);
        }
        let sign = (value & 0x8000) << 16;
        let fraction = value & 0x3ff;
        let exponent = (value >> 10) & 31;
        match exponent {
            0 => f32::from_bits(sign | (103 << 23)) * fraction as f32,
            31 => f32::from_bits(sign | (255 << 23) | (fraction << 13)),
            _ => f32::from_bits(sign | ((exponent + 112) << 23) | (fraction << 13)),
        }
    };
    let (a, b) = (decode(a), decode(b));
    match comparison {
        0 => a == b,
        4 => a != b,
        1 => a >= b,
        5 => a < b,
        3 => a > b,
        7 => a <= b,
        _ => false,
    }
}

pub(super) enum LowOverheadBranch {
    Start {
        source: usize,
        skip_offset: Option<u32>,
        tail_size: Option<u32>,
    },
    End {
        offset: u32,
        tail: bool,
        forever: bool,
    },
    ClearTail,
}

impl LowOverheadBranch {
    pub(super) fn decode(high: u32, low: u32) -> Option<Self> {
        let instruction = high << 16 | low;
        let offset = ((low & 0x7fe) << 1) | ((low >> 10) & 2);
        if instruction == 0xf00f_e001 {
            return Some(Self::ClearTail);
        }
        if instruction & 0xffcf_f001 == 0xf00f_c001 {
            return Some(Self::End {
                offset,
                tail: high & 0x10 != 0,
                forever: high & 0x20 != 0,
            });
        }
        let skip_offset = if instruction & 0xff80_f001 == 0xf000_c001 {
            Some(offset)
        } else if instruction & 0xff80_ffff == 0xf000_e001 {
            None
        } else {
            return None;
        };
        let source = (high & 15) as usize;
        if matches!(source, 13 | 15) {
            return None;
        }
        Some(Self::Start {
            source,
            skip_offset,
            tail_size: (high & 0x40 == 0).then_some((high >> 4) & 3),
        })
    }
}

impl Thumb {
    pub(super) fn execute_low_overhead_branch(
        &mut self,
        branch: LowOverheadBranch,
        pc: u32,
        next: u32,
        registers: &mut [u32; 32],
        bus: &mut Bus,
    ) -> Result<u32, String> {
        const TAIL_SIZE_MASK: u32 = 7 << 16;
        let tail_size = (self.fpscr & TAIL_SIZE_MASK) >> 16;
        match branch {
            LowOverheadBranch::Start {
                source,
                skip_offset,
                tail_size,
            } => {
                let count = registers[source];
                if count == 0
                    && let Some(offset) = skip_offset
                {
                    return Ok(next.wrapping_add(offset));
                }
                registers[14] = count;
                if let Some(size) = tail_size {
                    self.create_fp_context(bus);
                    self.fpscr = (self.fpscr & !TAIL_SIZE_MASK) | (size << 16);
                }
            }
            LowOverheadBranch::End {
                offset,
                tail,
                forever,
            } => {
                if !tail && tail_size != 4 && self.fp_active {
                    self.branch_exception = BranchException::Fault;
                    return self.invalid_state_fault(pc, registers, bus);
                }
                if forever {
                    return Ok(next.wrapping_sub(offset));
                }
                let lanes = if tail { 16 >> tail_size } else { 1 };
                if registers[14] > lanes {
                    registers[14] -= lanes;
                    return Ok(next.wrapping_sub(offset));
                }
                if tail {
                    self.fpscr = (self.fpscr & !TAIL_SIZE_MASK) | (4 << 16);
                }
            }
            LowOverheadBranch::ClearTail => {
                self.create_fp_context(bus);
                self.fpscr = (self.fpscr & !TAIL_SIZE_MASK) | (4 << 16);
            }
        }
        Ok(next)
    }
}

impl Thumb {
    pub(super) fn execute_long_shift(
        &mut self,
        high: u32,
        low: u32,
        registers: &mut [u32; 32],
    ) -> bool {
        let upper = (((low >> 9) & 7) * 2 + 1) as usize;
        if upper >= 13 {
            return false;
        }
        let lower = (high & 14) as usize;
        let instruction = high << 16 | low;
        let imm = ((low >> 6) & 3) | ((low >> 10) & 28);
        let imm = if imm == 0 { 32 } else { imm as i32 };
        let register = (low >> 12) as usize;
        let immediate = match instruction & 0xfff1_813f {
            0xea50_010f => Some((imm, false, false, None)),
            0xea50_011f => Some((-imm, false, false, None)),
            0xea50_012f => Some((-imm, true, false, None)),
            0xea51_010f => Some((imm, false, false, Some(64))),
            0xea51_011f => Some((-imm, false, true, None)),
            0xea51_012f => Some((-imm, true, true, None)),
            0xea51_013f => Some((imm, true, false, Some(64))),
            _ => None,
        };
        let (shift, signed, rounding, saturate) = if let Some(config) = immediate {
            config
        } else {
            if matches!(register, 13 | 15) || register == lower || register == upper {
                return false;
            }
            let shift = i32::from(registers[register] as i8);
            let saturation = if low & 0x80 != 0 { 48 } else { 64 };
            match instruction & 0xfff1_017f {
                0xea50_010d if low & 0x80 == 0 => (shift, false, false, None),
                0xea50_012d if low & 0x80 == 0 => (-shift, true, false, None),
                0xea51_010d => (shift, false, true, Some(saturation)),
                0xea51_012d => (-shift, true, true, Some(saturation)),
                _ => return false,
            }
        };
        let input = u64::from(registers[lower]) | (u64::from(registers[upper]) << 32);
        let value = if signed {
            i128::from(input as i64)
        } else {
            i128::from(input)
        };
        let result = if shift < 0 {
            let count = shift.unsigned_abs();
            let width = saturate.unwrap_or(64);
            if count > width || count == width && (!rounding || signed) {
                if signed && !rounding && value < 0 {
                    -1
                } else {
                    0
                }
            } else {
                let bias = if rounding { 1i128 << (count - 1) } else { 0 };
                (value + bias) >> count
            }
        } else if shift >= 64 {
            if saturate.is_some() {
                value.signum() * (1i128 << 64)
            } else {
                0
            }
        } else {
            value << shift
        };
        let result = if let Some(bits) = saturate {
            let (min, max) = if signed {
                (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)
            } else {
                (0, (1i128 << bits) - 1)
            };
            let clamped = result.clamp(min, max);
            self.saturation |= clamped != result;
            clamped as u64
        } else {
            result as u64
        };
        registers[lower] = result as u32;
        registers[upper] = (result >> 32) as u32;
        true
    }
}

#[cfg(test)]
mod arithmetic_tests {
    use super::*;

    #[test]
    fn predicated_byte_dot_product_accumulates_signed_lanes() {
        let mut cpu = Thumb::default();
        cpu.fpscr = 4 << 16;
        cpu.vpr = 0x88_0007;
        let mut registers = [0; 32];
        registers[4] = 8;
        cpu.write_vector(0, 0x05_04_03_fe, u16::MAX);
        cpu.write_vector(3, 0x07_ff_02_06, u16::MAX);
        let operation = VectorArithmetic::decode(0xeef0, 0x4f26).unwrap();
        cpu.execute_vector_arithmetic(operation, &mut registers);
        assert_eq!(registers[4], 0xffff_fffe);
    }

    #[test]
    fn vector_modified_immediates_can_replace_set_and_clear_bits() {
        let mut cpu = Thumb::default();
        cpu.fpscr = 4 << 16;
        let mut registers = [0; 32];
        for (high, low, word) in [
            (0xef80, 0x0051, 1u32),
            (0xef82, 0x015a, 43),
            (0xef82, 0x017a, 1),
            (0xef82, 0x0e5a, 0x2a2a_2a2a),
        ] {
            let operation = VectorArithmetic::decode(high, low).unwrap();
            cpu.execute_vector_arithmetic(operation, &mut registers);
            assert_eq!(cpu.vector(0), u128::from(word) * 0x00000001_00000001_00000001_00000001);
        }
    }

    #[test]
    fn structure_load_updates_only_lanes_owned_by_each_pattern() {
        let mut cpu = Thumb::default();
        cpu.fpscr = 4 << 16;
        cpu.write_vector(0, u128::MAX, u16::MAX);
        cpu.write_vector(1, u128::MAX, u16::MAX);
        let mut bus = Bus::default();
        bus.map_ram(0x1000, 32).unwrap();
        let bytes = std::array::from_fn::<_, 32, _>(|index| index as u8);
        bus.memory(0x1000, 32).unwrap().copy_from_slice(&bytes);
        let mut registers = [0; 32];
        registers[0] = 0x1000;
        for low in [0x1e00, 0x1e20] {
            let load = VectorTransfer::decode(0xfc90, low).unwrap();
            cpu.execute_vector_transfer(load, 0xfc90, low, &mut registers, &mut bus, &mut std::io::sink()).unwrap();
            for channel in 0..2 {
                let expected = std::array::from_fn::<_, 16, _>(|lane| {
                    if low == 0x1e20 || !(4..12).contains(&lane) {
                        bytes[lane * 2 + channel]
                    } else {
                        255
                    }
                });
                assert_eq!(cpu.vector(channel), u128::from_le_bytes(expected));
            }
        }
    }

    #[test]
    fn vector_address_writeback_and_byte_loads_use_their_encoded_width() {
        let mut cpu = Thumb::default();
        cpu.fpscr = 4 << 16;
        let mut bus = Bus::default();
        bus.map_ram(0x1000, 0x100).unwrap();
        let mut registers = [0; 32];
        registers[1] = 0x1000;
        let bytes = std::array::from_fn::<_, 16, _>(|index| index as u8);
        bus.memory(0x1000, 16).unwrap().copy_from_slice(&bytes);
        let mut output = std::io::sink();
        let mut transfer = |cpu: &mut Thumb, high, low| {
            cpu.execute_vector_transfer(
                VectorTransfer::decode(high, low).unwrap(), high, low,
                &mut registers, &mut bus, &mut output,
            ).unwrap();
        };
        transfer(&mut cpu, 0xed91, 0x9e00);
        assert_eq!(cpu.vector(4), u128::from_le_bytes(bytes));
        transfer(&mut cpu, 0xed91, 0x0e80);
        assert_eq!(cpu.vector(0), 0x0007_0006_0005_0004_0003_0002_0001_0000);
        cpu.write_vector(2, 0x100c_00001008_00001004_00001000, u16::MAX);
        transfer(&mut cpu, 0xfdb4, 0x7e00);
        assert_eq!(cpu.vector(3), u128::from_le_bytes(bytes));
        transfer(&mut cpu, 0xfdb4, 0x7e01);
        assert_eq!(cpu.vector(2), 0x1010_0000100c_00001008_00001004);
    }

    #[test]
    fn predicated_vector_store_leaves_inactive_words_unchanged() {
        let mut cpu = Thumb::default();
        cpu.fpscr = 4 << 16;
        cpu.vpr = 0x88_000f;
        cpu.write_vector(0, u128::MAX, u16::MAX);
        let mut bus = Bus::default();
        bus.map_ram(0x1000, 16).unwrap();
        let mut registers = [0; 32];
        registers[0] = 0x1000;
        let transfer = VectorTransfer::decode(0xed80, 0x1f00).unwrap();
        cpu.execute_vector_transfer(transfer, 0xed80, 0x1f00, &mut registers, &mut bus, &mut std::io::sink()).unwrap();
        assert_eq!(bus.memory(0x1000, 16).unwrap(), &[255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(cpu.vpr, 0xf);
    }

    #[test]
    fn vector_shift_and_conversion_apply_signedness_and_rounding() {
        let mut cpu = Thumb::default();
        cpu.fpscr = (4 << 16) | (1 << 22);
        let mut registers = [0; 32];
        cpu.write_vector(1, u128::from((-4i32) as u32), u16::MAX);
        let shift = VectorArithmetic::decode(0xefbf, 0x0052).unwrap();
        cpu.execute_vector_arithmetic(shift, &mut registers);
        assert_eq!(cpu.vector(0) as u32, (-2i32) as u32);
        cpu.write_vector(1, 16_777_217, u16::MAX);
        let convert = VectorArithmetic::decode(0xffbb, 0x0642).unwrap();
        cpu.execute_vector_arithmetic(convert, &mut registers);
        assert_eq!(f32::from_bits(cpu.vector(0) as u32), 16_777_218.0);
        assert_ne!(cpu.fpscr & (1 << 4), 0);
    }

    #[test]
    fn vector_select_reverse_and_widen_preserve_lane_order() {
        let mut cpu = Thumb::default();
        cpu.fpscr = 4 << 16;
        let mut registers = [0; 32];
        let words = |lanes: [u32; 4]| {
            lanes.into_iter().enumerate().fold(0u128, |bits, (index, lane)| {
                bits | u128::from(lane) << (index * 32)
            })
        };
        cpu.write_vector(1, words([1, 2, 3, 4]), u16::MAX);
        cpu.write_vector(2, words([5, 6, 7, 8]), u16::MAX);
        cpu.vpr = 0xf0f0;
        for (high, low, result) in [
            (0xfe33, 0x0f05, words([5, 2, 7, 4])),
            (0xffb8, 0x0042, words([2, 1, 4, 3])),
            (0xfe23, 0x0e04, 5 | (21u128 << 64)),
            (0xfe23, 0x1e04, 12 | (32u128 << 64)),
            (0xef22, 0x0844, words([6, 8, 10, 12])),
        ] {
            let instruction = VectorArithmetic::decode(high, low).unwrap();
            cpu.execute_vector_arithmetic(instruction, &mut registers);
            assert_eq!(cpu.vector(0), result);
        }
    }

    #[test]
    fn floating_multiply_and_accumulate_respect_tail_predication() {
        let mut cpu = Thumb::default();
        cpu.fpscr = 4 << 16;
        let mut registers = [0; 32];
        registers[3] = 2.0f32.to_bits();
        let splat = |value: f32| u128::from(value.to_bits()) * 0x00000001_00000001_00000001_00000001;
        cpu.write_vector(3, splat(3.0), u16::MAX);
        let multiply = VectorArithmetic::decode(0xee37, 0x6e63).unwrap();
        cpu.execute_vector_arithmetic(multiply, &mut registers);
        assert_eq!(cpu.vector(3), splat(6.0));

        registers[3] = 2;
        let count = PredicateInstruction::decode(0xf023, 0xe801).unwrap();
        cpu.execute_vector_predicate(count, &registers);
        assert_eq!(cpu.vpr as u16, 0x00ff);
        cpu.execute_vector_predicate(PredicateInstruction::Start(8), &registers);
        cpu.write_vector(2, splat(2.0), u16::MAX);
        cpu.write_vector(1, splat(4.0), u16::MAX);
        let fma = VectorArithmetic::decode(0xef04, 0x6c52).unwrap();
        cpu.execute_vector_arithmetic(fma, &mut registers);
        assert_eq!(
            cpu.vector(3),
            (splat(6.0) & (!0u128 << 64)) | (splat(14.0) & u128::from(u64::MAX))
        );
    }
}
