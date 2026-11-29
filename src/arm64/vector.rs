pub(super) fn integer(word: u32, left: u128, right: u128, prior: u128) -> Option<u128> {
    let quad = word & (1 << 30) != 0;
    let width = if quad { 128 } else { 64 };
    let mask = if quad { u128::MAX } else { u64::MAX.into() };
    let key = word & 0xbfe0_fc00;
    let result = match key {
        0x0e20_1c00 => left & right,
        0x0e60_1c00 => left & !right,
        0x0ea0_1c00 => left | right,
        0x0ee0_1c00 => left | !right,
        0x2e20_1c00 => left ^ right,
        0x2e60_1c00 => left & prior | right & !prior,
        0x2ea0_1c00 => prior & !right | left & right,
        0x2ee0_1c00 => prior & right | left & !right,
        0x2e20_9c00 => {
            const LANES: u128 = u128::from_le_bytes([1; 16]);
            (0..8).fold(0, |result, bit| {
                let lane_mask = ((right >> bit) & LANES) * 0xff;
                let shifted_mask = u128::from_le_bytes([0xff << bit; 16]);
                result ^ ((left << bit) & shifted_mask & lane_mask)
            })
        }
        _ => {
            if word & 0xbfe0_8400 == 0x2e00_0000 {
                let bits = ((word >> 11) & 15) * 8;
                if bits >= width {
                    return None;
                }
                return Some(if bits == 0 {
                    left & mask
                } else {
                    ((left & mask) >> bits | right << (width - bits)) & mask
                });
            }
            if word & 0xbf80_fc00 == 0x0f00_8400 {
                return narrow_shift(word, left, prior);
            }
            let shift_opcode = word & 0x9f80_fc00;
            if matches!(shift_opcode, 0x0f00_0400 | 0x0f00_5400) {
                let immediate = (word >> 16) & 127;
                if immediate < 8 {
                    return None;
                }
                let element = 1 << (31 - immediate.leading_zeros());
                if element == 64 && !quad {
                    return None;
                }
                let left_shift = shift_opcode == 0x0f00_5400;
                let unsigned = word & (1 << 29) != 0;
                let shift = if left_shift { immediate - element } else { 2 * element - immediate };
                let lane_mask = (1u128 << element) - 1;
                return Some((0..width / element).fold(0, |result, lane| {
                    let offset = lane * element;
                    let input = (left >> offset) & lane_mask;
                    let value = if left_shift {
                        let shifted = (input << shift) & lane_mask;
                        let insert_mask = if unsigned { (1u128 << shift) - 1 } else { 0 };
                        shifted | (prior >> offset) & insert_mask
                    } else if unsigned {
                        input >> shift
                    } else {
                        let signed = ((input << (128 - element)) as i128) >> (128 - element);
                        (signed >> shift) as u128 & lane_mask
                    };
                    result | value << offset
                }));
            }
            return lanes(word, left, right);
        }
    };
    Some(result & mask)
}

fn narrow_shift(word: u32, input: u128, prior: u128) -> Option<u128> {
    let immediate = (word >> 16) & 127;
    if immediate < 8 || immediate >= 64 {
        return None;
    }
    let element = 1 << (31 - immediate.leading_zeros());
    let input_width = element * 2;
    let shift = input_width - immediate;
    let mask = (1u128 << element) - 1;
    let output = (0..64 / element).fold(0, |result, lane| {
        result | ((input >> (lane * input_width + shift)) & mask) << (lane * element)
    });
    Some(if word & (1 << 30) != 0 { u128::from(prior as u64) | output << 64 } else { output })
}

fn lanes(word: u32, left: u128, right: u128) -> Option<u128> {
    let quad = word & (1 << 30) != 0;
    let width = if quad { 128 } else { 64 };
    let size = (word >> 22) & 3;
    let element = 8 << size;
    let lane_mask = (1u128 << element) - 1;
    let lane_at = |value, index| (value >> (element * index)) & lane_mask;
    let signed = |value: u128| ((value << (128 - element)) as i128) >> (128 - element);
    let count = width / element;
    let compare = if matches!(word & 0xbf3f_fc00, 0x0e20_8800 | 0x2e20_8800 | 0x0e20_9800 | 0x2e20_9800 | 0x0e20_a800) {
        Some((0, word & 0xbf3f_fc00))
    } else if matches!(word & 0xbf20_fc00, 0x0e20_8c00 | 0x2e20_8c00 | 0x0e20_3400 | 0x2e20_3400 | 0x0e20_3c00 | 0x2e20_3c00) {
        Some((right, word & 0xbf20_fc00))
    } else {
        None
    };
    if let Some((right, operation)) = compare {
        if count == 1 {
            return None;
        }
        return Some((0..count).fold(0, |result, index| {
            let (lhs, rhs) = (lane_at(left, index), lane_at(right, index));
            let condition = match operation {
                0x0e20_8800 | 0x0e20_3400 => signed(lhs) > signed(rhs),
                0x2e20_8800 | 0x0e20_3c00 => signed(lhs) >= signed(rhs),
                0x0e20_9800 | 0x2e20_8c00 => lhs == rhs,
                0x2e20_9800 => signed(lhs) <= signed(rhs),
                0x0e20_a800 => signed(lhs) < signed(rhs),
                0x2e20_3400 => lhs > rhs,
                0x2e20_3c00 => lhs >= rhs,
                0x0e20_8c00 => lhs & rhs != 0,
                _ => unreachable!(),
            };
            result | (if condition { lane_mask } else { 0 }) << (element * index)
        }));
    }
    Some(match word & 0xbf3f_fc00 {
        0x0e31_b800 if size < 3 && (quad || size < 2) =>
            (0..count).map(|i| lane_at(left, i)).sum::<u128>() & lane_mask,
        0x2e30_3800 if size < 3 && (quad || size < 2) =>
            (0..count).map(|i| lane_at(left, i)).sum::<u128>(),
        0x2e31_a800 if size < 3 && (quad || size < 2) =>
            (0..count).map(|i| lane_at(left, i)).min()?,
        0x2e30_a800 if size < 3 && (quad || size < 2) =>
            (0..count).map(|i| lane_at(left, i)).max()?,
        _ if matches!(word & 0xbf20_fc00,
            0x0e20_bc00 | 0x0e20_a400 | 0x0e20_ac00 | 0x2e20_a400 | 0x2e20_ac00)
            && count > 1 && (size < 3 || word & 0xbf20_fc00 == 0x0e20_bc00) =>
        {
            let operation = word & 0xbf20_fc00;
            (0..count).fold(0, |result, index| {
                let source = if index < count / 2 { left } else { right };
                let i = (index % (count / 2)) * 2;
                let (first, second) = (lane_at(source, i), lane_at(source, i + 1));
                let lane = match operation {
                    0x0e20_bc00 => (first + second) & lane_mask,
                    0x0e20_a400 => if signed(first) > signed(second) { first } else { second },
                    0x0e20_ac00 => if signed(first) < signed(second) { first } else { second },
                    0x2e20_a400 => first.max(second),
                    0x2e20_ac00 => first.min(second),
                    _ => unreachable!(),
                };
                result | lane << (index * element)
            })
        }
        _ => return None,
    })
}
