// ROM scrambling follows Renode, copyright (c) 2010-2026 Antmicro, MIT.
use tiny_keccak::{CShake, Hasher};

const PRESENT_INV: [u64; 16] = [5, 14, 15, 8, 12, 1, 2, 13, 11, 4, 6, 3, 0, 7, 9, 10];
const PRINCE_FORWARD: [u64; 16] = [11, 15, 3, 2, 10, 12, 9, 1, 6, 7, 8, 0, 14, 5, 13, 4];
const PRINCE_INV: [u64; 16] = [11, 7, 3, 2, 15, 13, 8, 9, 10, 6, 4, 0, 5, 14, 12, 1];
const MATRIX: [u64; 16] = [
    0x0111, 0x2220, 0x4404, 0x8088, 0x1011, 0x0222, 0x4440, 0x8808, 0x1101, 0x2022, 0x0444, 0x8880,
    0x1110, 0x2202, 0x4044, 0x0888,
];

pub struct DecodedRom {
    pub bytes: Vec<u8>,
    pub ecc_errors: Vec<usize>,
    pub digest: [u8; 32],
    pub expected_digest: [u8; 32],
}

pub fn decode(
    input: impl std::io::BufRead,
    size: usize,
    nonce: u64,
    key: u128,
) -> Result<DecodedRom, String> {
    let words = size / 4;
    if words <= 8 || size % 4 != 0 {
        return Err(
            "OpenTitan ROM size must be a multiple of four bytes and exceed 32 bytes".into(),
        );
    }
    let width = usize::BITS - (words - 1).leading_zeros();
    let address_key = nonce >> (64 - width);
    let data_nonce = nonce << width;
    let mut bytes = vec![0; size];
    let mut digest_data = vec![0u64; words - 8];
    let mut expected_digest = [0; 32];
    let mut ecc_errors = Vec::new();
    for (address, data) in crate::vmem::read_words(input)? {
        if address >> width != 0 || data >> 39 != 0 {
            return Err(format!(
                "OpenTitan ROM VMEM word at {address:#x} is out of range"
            ));
        }
        let index = present_inverse(address, address_key, width) as usize;
        if index >= words {
            return Err(format!(
                "OpenTitan ROM logical word {index:#x} is out of range"
            ));
        }
        if let Some(digest_word) = digest_data.get_mut(index) {
            *digest_word = data;
        } else {
            let offset = (index - digest_data.len()) * 4;
            expected_digest[offset..offset + 4].copy_from_slice(&(data as u32).to_le_bytes());
        }
        let mask = prince_rom(data_nonce | index as u64, (key >> 64) as u64, key as u64);
        let codeword = (present_inverse(data, 0, 39) ^ mask) & ((1 << 39) - 1);
        let decoded = codeword as u32;
        if index < words - 8 && codeword >> 32 != u64::from(hsiao_ecc(decoded)) {
            ecc_errors.push(index);
        }
        bytes[index * 4..index * 4 + 4].copy_from_slice(&decoded.to_le_bytes());
    }

    let mut hash = CShake::v256(b"", b"ROM_CTRL");
    for word in digest_data {
        hash.update(&word.to_le_bytes());
    }
    let mut digest = [0; 32];
    hash.finalize(&mut digest);
    Ok(DecodedRom {
        bytes,
        ecc_errors,
        digest,
        expected_digest,
    })
}

fn hsiao_ecc(word: u32) -> u32 {
    const MASKS: [u32; 7] = [
        0x2606bd25, 0xdeba8050, 0x413d89aa, 0x31234ed1, 0xc2c1323b, 0x2dcc624c, 0x98505586,
    ];
    let mut ecc = 0;
    for (bit, mask) in MASKS.into_iter().enumerate() {
        let parity = ((word & mask).count_ones() ^ bit as u32) & 1;
        ecc |= parity << bit;
    }
    ecc
}

fn substitute(data: u64, width: u32, table: &[u64; 16]) -> u64 {
    // Preserve the incomplete high nibble.
    let mut result = if width == 64 {
        0
    } else {
        data & (u64::MAX << (width / 4 * 4))
    };
    for shift in (0..width / 4 * 4).step_by(4) {
        result |= table[((data >> shift) & 15) as usize] << shift;
    }
    result
}

fn present_inverse(mut state: u64, key: u64, width: u32) -> u64 {
    let half = width / 2;
    for _ in 0..2 {
        state ^= key;
        let mut spread = state & ((width as u64 & 1) << (width - 1));
        for bit in 0..half {
            spread |= ((state >> bit) & 1) << (2 * bit);
            spread |= ((state >> (half + bit)) & 1) << (2 * bit + 1);
        }
        state = substitute(spread.reverse_bits() >> (64 - width), width, &PRESENT_INV);
    }
    state ^ key
}

fn multiply(data: u64) -> u64 {
    let mut result = 0;
    for block in 0..4 {
        let rotation = if block == 1 || block == 2 { 12 } else { 0 };
        for bit in 0..16 {
            if data & (1 << (block * 16 + bit)) != 0 {
                result ^= MATRIX[(bit + rotation) % 16] << (block * 16);
            }
        }
    }
    result
}

fn shift_rows(data: u64, inverse: bool) -> u64 {
    let mut result = 0;
    for row in 0..4 {
        let mask = 0xf000_f000_f000_f000 >> (row * 4);
        let shift = if inverse { row * 16 } else { (4 - row) * 16 };
        result |= (data & mask).rotate_right(shift);
    }
    result
}

fn prince_rom(data: u64, k0: u64, k1: u64) -> u64 {
    let mut state = data ^ k0 ^ k1;
    for (constant, key) in [(0x1319_8a2e_0370_7344, k0), (0xa409_3822_299f_31d0, k1)] {
        state =
            shift_rows(multiply(substitute(state, 64, &PRINCE_FORWARD)), false) ^ constant ^ key;
    }
    state = substitute(
        multiply(substitute(state, 64, &PRINCE_FORWARD)),
        64,
        &PRINCE_INV,
    );
    for (constant, key) in [(0x64a5_1195_e0e3_610d, k1), (0xd3b5_a399_ca0c_2399, k0)] {
        state = substitute(
            multiply(shift_rows(state ^ constant ^ key, true)),
            64,
            &PRINCE_INV,
        );
    }
    state ^ k0.rotate_right(1) ^ (k0 >> 63) ^ k1 ^ 0xc0ac_29b7_c97c_50dd
}

pub(crate) struct Controller {
    pub name: String,
    pub base: u32,
    pub memory: u32,
    pub size: usize,
    pub nonce: u64,
    pub key: u128,
    pub fatal_alert: Option<(String, u32)>,
    digest: [u8; 32],
    expected_digest: [u8; 32],
    cause: u32,
}

impl Controller {
    pub const SIZE: u32 = 0x1000;

    pub fn new(name: String, base: u32, memory: u32, size: usize, nonce: u64, key: u128) -> Self {
        Self {
            name,
            base,
            memory,
            size,
            nonce,
            key,
            fatal_alert: None,
            digest: [0; 32],
            expected_digest: [0; 32],
            cause: 0,
        }
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    pub fn offset(&self, address: u32, width: usize) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (width == 4 && offset % 4 == 0 && offset < Self::SIZE).then_some(offset)
    }

    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            0x04 => self.cause,
            0x08..=0x24 => Self::digest_word(&self.digest, offset - 0x08),
            0x28..=0x44 => Self::digest_word(&self.expected_digest, offset - 0x28),
            _ => 0,
        }
    }

    fn digest_word(digest: &[u8; 32], offset: u32) -> u32 {
        let offset = offset as usize;
        u32::from_le_bytes(digest[offset..offset + 4].try_into().unwrap())
    }

    pub fn write(&mut self, offset: u32, value: u32) -> bool {
        let alert = offset == 0 && value & 1 != 0;
        if alert {
            self.cause |= 3;
        }
        alert
    }

    pub fn install_digest(&mut self, image: DecodedRom) {
        self.digest = image.digest;
        self.expected_digest = image.expected_digest;
        self.cause = (self.cause & 1) | self.integrity_cause();
    }

    pub fn reset(&mut self) {
        self.cause = self.integrity_cause();
    }

    fn integrity_cause(&self) -> u32 {
        u32::from(self.digest != self.expected_digest) << 1
    }
}

crate::snapshot::device_state!(Controller {
    name, base, memory, size, nonce, key, fatal_alert, digest, expected_digest, cause,
});
