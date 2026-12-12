//! Dependency-free ISO/IEC 18004 Model 2 QR codes: byte mode, versions 1–28, level L.

/// Maximum UTF-8 byte length accepted by [`encode_qr_rgba`].
pub const MAX_QR_CHARS: usize = 1500;

#[derive(Debug, Clone)]
pub struct QrRgba {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

// Per version: ECC codewords per block, group 1 count, group 1 data
// codewords per block, group 2 count. Group 2 blocks have one extra data byte.
const ECC_BLOCKS: [[usize; 4]; 28] = [
    [7, 1, 19, 0],
    [10, 1, 34, 0],
    [15, 1, 55, 0],
    [20, 1, 80, 0],
    [26, 1, 108, 0],
    [18, 2, 68, 0],
    [20, 2, 78, 0],
    [24, 2, 97, 0],
    [30, 2, 116, 0],
    [18, 2, 68, 2],
    [20, 4, 81, 0],
    [24, 2, 92, 2],
    [26, 4, 107, 0],
    [30, 3, 115, 1],
    [22, 5, 87, 1],
    [24, 5, 98, 1],
    [28, 1, 107, 5],
    [30, 5, 120, 1],
    [28, 3, 113, 4],
    [28, 3, 107, 5],
    [28, 4, 116, 4],
    [28, 2, 111, 7],
    [30, 4, 121, 5],
    [30, 6, 117, 4],
    [26, 8, 106, 4],
    [28, 10, 114, 2],
    [30, 8, 122, 4],
    [30, 3, 117, 10],
];

const ALIGNMENT_CENTERS: [&[usize]; 28] = [
    &[],
    &[6, 18],
    &[6, 22],
    &[6, 26],
    &[6, 30],
    &[6, 34],
    &[6, 22, 38],
    &[6, 24, 42],
    &[6, 26, 46],
    &[6, 28, 50],
    &[6, 30, 54],
    &[6, 32, 58],
    &[6, 34, 62],
    &[6, 26, 46, 66],
    &[6, 26, 48, 70],
    &[6, 26, 50, 74],
    &[6, 30, 54, 78],
    &[6, 30, 56, 82],
    &[6, 30, 58, 86],
    &[6, 34, 62, 90],
    &[6, 28, 50, 72, 94],
    &[6, 26, 50, 74, 98],
    &[6, 30, 54, 78, 102],
    &[6, 28, 54, 80, 106],
    &[6, 32, 58, 84, 110],
    &[6, 30, 58, 86, 114],
    &[6, 34, 62, 90, 118],
    &[6, 26, 50, 74, 98, 122],
];

/// Encodes nonempty bytes in the smallest fitting version at error correction level L.
///
/// Returns `(side_in_modules, row_major_modules)`, where `true` means dark.
/// The matrix excludes the quiet zone. Returns `None` above the V28-L byte-mode
/// payload capacity of 1,528 bytes (1,531 data codewords including the header).
pub fn encode_qr_matrix(data: &[u8]) -> Option<(usize, Vec<bool>)> {
    if data.is_empty() {
        return None;
    }
    let version = (1..=28).find(|&version| {
        let count_bits = if version < 10 { 8 } else { 16 };
        data.len() <= (data_capacity(version) * 8 - 4 - count_bits) / 8
    })?;
    let codewords = interleave(&encode_data(data, version), version);
    let mut matrix = Matrix::new(version);
    matrix.place_data(&codewords);

    let mut best_mask = 0;
    let mut best_penalty = usize::MAX;
    for mask in 0..8 {
        matrix.apply_mask(mask);
        matrix.draw_format(mask);
        let penalty = matrix.penalty();
        if penalty < best_penalty {
            best_mask = mask;
            best_penalty = penalty;
        }
        matrix.apply_mask(mask);
    }
    matrix.apply_mask(best_mask);
    matrix.draw_format(best_mask);
    Some((matrix.size, matrix.modules))
}

/// Renders UTF-8 bytes with a four-module white quiet zone and opaque RGBA colors.
///
/// The integer scale is `(max_px / total_modules).max(1)`, so a small `max_px`
/// still produces a complete symbol at one pixel per module. Returns `None`
/// for empty text, text above [`MAX_QR_CHARS`] bytes, or an unallocatable image.
pub fn encode_qr_rgba(text: &str, max_px: u32) -> Option<QrRgba> {
    if text.is_empty() || text.len() > MAX_QR_CHARS {
        return None;
    }
    let (size, modules) = encode_qr_matrix(text.as_bytes())?;
    let total_modules = (size + 8) as u32;
    let scale = (max_px / total_modules).max(1);
    let width = total_modules * scale;
    let side = usize::try_from(width).ok()?;
    let byte_len = side.checked_mul(side)?.checked_mul(4)?;
    let mut rgba = Vec::new();
    rgba.try_reserve_exact(byte_len).ok()?;
    rgba.resize(byte_len, 255);

    let scale = scale as usize;
    for y in 0..size {
        for x in 0..size {
            if modules[y * size + x] {
                let left = (x + 4) * scale;
                let top = (y + 4) * scale;
                for row in top..top + scale {
                    let start = (row * side + left) * 4;
                    for pixel in rgba[start..start + scale * 4].as_chunks_mut::<4>().0 {
                        pixel.copy_from_slice(&[11, 14, 23, 255]);
                    }
                }
            }
        }
    }
    Some(QrRgba {
        width,
        height: width,
        rgba,
    })
}

fn data_capacity(version: usize) -> usize {
    let [_, short_count, short_len, long_count] = ECC_BLOCKS[version - 1];
    short_count * short_len + long_count * (short_len + 1)
}

fn append_bits(bits: &mut Vec<bool>, value: usize, count: usize) {
    bits.extend((0..count).rev().map(|shift| value >> shift & 1 != 0));
}

fn encode_data(data: &[u8], version: usize) -> Vec<u8> {
    let capacity = data_capacity(version);
    let mut bits = Vec::with_capacity(capacity * 8);
    append_bits(&mut bits, 0b0100, 4);
    append_bits(&mut bits, data.len(), if version < 10 { 8 } else { 16 });
    for &byte in data {
        append_bits(&mut bits, usize::from(byte), 8);
    }
    bits.resize(bits.len() + (capacity * 8 - bits.len()).min(4), false);
    bits.resize(bits.len().div_ceil(8) * 8, false);
    let mut codewords: Vec<u8> = bits
        .as_chunks::<8>()
        .0
        .iter()
        .map(|chunk| {
            chunk
                .iter()
                .fold(0, |byte, &bit| (byte << 1) | u8::from(bit))
        })
        .collect();
    let mut pad = 0xEC;
    while codewords.len() < capacity {
        codewords.push(pad);
        pad ^= 0xEC ^ 0x11;
    }
    codewords
}

fn gf_mul(a: u8, mut b: u8) -> u8 {
    let mut a = u16::from(a);
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        b >>= 1;
        a <<= 1;
        if a & 0x100 != 0 {
            a ^= 0x11D;
        }
    }
    product as u8
}

fn rs_generator(degree: usize) -> Vec<u8> {
    // Coefficients in descending order, including the leading coefficient 1.
    let mut generator = vec![1];
    let mut root = 1;
    for _ in 0..degree {
        let mut next = vec![0; generator.len() + 1];
        for (i, &coefficient) in generator.iter().enumerate() {
            next[i] ^= coefficient;
            next[i + 1] ^= gf_mul(coefficient, root);
        }
        generator = next;
        root = gf_mul(root, 2);
    }
    generator
}

fn rs_remainder(data: &[u8], generator: &[u8]) -> Vec<u8> {
    let mut dividend = data.to_vec();
    dividend.resize(data.len() + generator.len() - 1, 0);
    for i in 0..data.len() {
        let factor = dividend[i];
        for (j, &coefficient) in generator.iter().enumerate() {
            dividend[i + j] ^= gf_mul(coefficient, factor);
        }
    }
    dividend[data.len()..].to_vec()
}

fn interleave(data: &[u8], version: usize) -> Vec<u8> {
    let [ecc_len, short_count, short_len, long_count] = ECC_BLOCKS[version - 1];
    let block_count = short_count + long_count;
    let generator = rs_generator(ecc_len);
    let mut blocks = Vec::with_capacity(block_count);
    let mut parity = Vec::with_capacity(block_count);
    let mut offset = 0;
    for block in 0..block_count {
        let len = short_len + usize::from(block >= short_count);
        let bytes = &data[offset..offset + len];
        blocks.push(bytes);
        parity.push(rs_remainder(bytes, &generator));
        offset += len;
    }
    debug_assert_eq!(offset, data.len());

    let mut result = Vec::with_capacity(data.len() + ecc_len * block_count);
    for column in 0..short_len + usize::from(long_count != 0) {
        for block in &blocks {
            if let Some(&byte) = block.get(column) {
                result.push(byte);
            }
        }
    }
    for column in 0..ecc_len {
        for block in &parity {
            result.push(block[column]);
        }
    }
    result
}

fn bch_code(value: usize, polynomial: usize, degree: usize) -> usize {
    let mut remainder = value;
    for _ in 0..degree {
        remainder <<= 1;
        if remainder & (1 << degree) != 0 {
            remainder ^= polynomial;
        }
    }
    (value << degree) | remainder
}

struct Matrix {
    size: usize,
    modules: Vec<bool>,
    function: Vec<bool>,
}

impl Matrix {
    fn new(version: usize) -> Self {
        let size = version * 4 + 17;
        let mut matrix = Self {
            size,
            modules: vec![false; size * size],
            function: vec![false; size * size],
        };
        for coordinate in 0..size {
            matrix.set_function(6, coordinate, coordinate % 2 == 0);
            matrix.set_function(coordinate, 6, coordinate % 2 == 0);
        }
        for (cx, cy) in [(3, 3), (size - 4, 3), (3, size - 4)] {
            for y in cy.saturating_sub(4)..=(cy + 4).min(size - 1) {
                for x in cx.saturating_sub(4)..=(cx + 4).min(size - 1) {
                    let distance = x.abs_diff(cx).max(y.abs_diff(cy));
                    matrix.set_function(x, y, distance != 2 && distance != 4);
                }
            }
        }
        let centers = ALIGNMENT_CENTERS[version - 1];
        for (row, &cy) in centers.iter().enumerate() {
            for (column, &cx) in centers.iter().enumerate() {
                if (row == 0 && (column == 0 || column == centers.len() - 1))
                    || (row == centers.len() - 1 && column == 0)
                {
                    continue;
                }
                for y in cy - 2..=cy + 2 {
                    for x in cx - 2..=cx + 2 {
                        matrix.set_function(x, y, x.abs_diff(cx).max(y.abs_diff(cy)) != 1);
                    }
                }
            }
        }
        matrix.draw_format(0);
        if version >= 7 {
            let bits = bch_code(version, 0x1F25, 12);
            for bit in 0..18 {
                let x = size - 11 + bit % 3;
                let y = bit / 3;
                let dark = bits >> bit & 1 != 0;
                matrix.set_function(x, y, dark);
                matrix.set_function(y, x, dark);
            }
        }
        matrix
    }

    fn set_function(&mut self, x: usize, y: usize, dark: bool) {
        self.modules[y * self.size + x] = dark;
        self.function[y * self.size + x] = true;
    }

    fn draw_format(&mut self, mask: usize) {
        // Level L's two-bit format indicator is 01.
        let bits = bch_code(0b01000 | mask, 0x537, 10) ^ 0x5412;
        for bit in 0..6 {
            self.set_function(8, bit, bits >> bit & 1 != 0);
        }
        self.set_function(8, 7, bits >> 6 & 1 != 0);
        self.set_function(8, 8, bits >> 7 & 1 != 0);
        self.set_function(7, 8, bits >> 8 & 1 != 0);
        for bit in 9..15 {
            self.set_function(14 - bit, 8, bits >> bit & 1 != 0);
        }
        for bit in 0..8 {
            self.set_function(self.size - 1 - bit, 8, bits >> bit & 1 != 0);
        }
        for bit in 8..15 {
            self.set_function(8, self.size - 15 + bit, bits >> bit & 1 != 0);
        }
        self.set_function(8, self.size - 8, true);
    }

    fn place_data(&mut self, codewords: &[u8]) {
        let mut bit = 0;
        let mut upward = true;
        for right in (1..self.size).rev().step_by(2) {
            // Skip the vertical timing pattern without changing scan direction.
            let right = if right <= 6 { right - 1 } else { right };
            for row in 0..self.size {
                let y = if upward { self.size - 1 - row } else { row };
                for x in [right, right - 1] {
                    let index = y * self.size + x;
                    if !self.function[index] {
                        self.modules[index] = bit < codewords.len() * 8
                            && codewords[bit / 8] >> (7 - bit % 8) & 1 != 0;
                        bit += 1;
                    }
                }
            }
            upward = !upward;
        }
        // Unused remainder modules, if any, are zero before masking.
        debug_assert!(bit >= codewords.len() * 8 && bit - codewords.len() * 8 < 8);
    }

    fn apply_mask(&mut self, mask: usize) {
        for y in 0..self.size {
            for x in 0..self.size {
                let index = y * self.size + x;
                if self.function[index] {
                    continue;
                }
                let invert = match mask {
                    0 => (x + y) % 2 == 0,
                    1 => y % 2 == 0,
                    2 => x % 3 == 0,
                    3 => (x + y) % 3 == 0,
                    4 => (y / 2 + x / 3) % 2 == 0,
                    5 => x * y % 2 + x * y % 3 == 0,
                    6 => (x * y % 2 + x * y % 3) % 2 == 0,
                    7 => ((x + y) % 2 + x * y % 3) % 2 == 0,
                    _ => unreachable!(),
                };
                self.modules[index] ^= invert;
            }
        }
    }

    fn penalty(&self) -> usize {
        let size = self.size;
        let mut score = 0;
        for coordinate in 0..size {
            score += line_penalty((0..size).map(|x| self.modules[coordinate * size + x]), size);
            score += line_penalty((0..size).map(|y| self.modules[y * size + coordinate]), size);
        }
        // Rule 2: count every overlapping monochrome 2×2 square.
        for y in 0..size - 1 {
            for x in 0..size - 1 {
                let index = y * size + x;
                let dark = self.modules[index];
                if [index + 1, index + size, index + size + 1]
                    .iter()
                    .all(|&other| self.modules[other] == dark)
                {
                    score += 3;
                }
            }
        }
        // Rule 4: ten points for each full 5% departure from 50% dark.
        let dark = self.modules.iter().filter(|&&bit| bit).count();
        score + (dark * 20).abs_diff(size * size * 10) / (size * size) * 10
    }
}

fn line_penalty(line: impl Iterator<Item = bool>, size: usize) -> usize {
    // Start/end with a light border for finder-like patterns at symbol edges.
    let mut runs = vec![size];
    let mut color = false;
    for dark in line {
        if dark == color {
            *runs.last_mut().unwrap() += 1;
        } else {
            runs.push(1);
            color = dark;
        }
    }
    if color {
        runs.push(size);
    } else {
        *runs.last_mut().unwrap() += size;
    }

    // Rule 1 excludes the synthetic border from actual module run lengths.
    let mut score = 0;
    for (index, &length) in runs.iter().enumerate() {
        let length =
            length - usize::from(index == 0) * size - usize::from(index == runs.len() - 1) * size;
        if length >= 5 {
            score += length - 2;
        }
    }
    // Rule 3: dark/light runs in the ratio 1:1:3:1:1, with at least four
    // light units on one side and one on the other. Check both orientations.
    for pattern in runs.windows(7).step_by(2) {
        let unit = pattern[1];
        if pattern[2] == unit && pattern[3] == 3 * unit && pattern[4] == unit && pattern[5] == unit
        {
            score += usize::from(pattern[0] >= 4 * unit && pattern[6] >= unit) * 40;
            score += usize::from(pattern[6] >= 4 * unit && pattern[0] >= unit) * 40;
        }
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;

    const BYTE_CAPACITIES: [usize; 28] = [
        17, 32, 53, 78, 106, 134, 154, 192, 230, 271, 321, 367, 425, 458, 520, 586, 644, 718, 792,
        858, 929, 1003, 1091, 1171, 1273, 1367, 1465, 1528,
    ];

    #[test]
    fn v1_matches_reference_matrix() {
        // Nayuki QR Code generator, byte mode, level L, automatic mask (2).
        let rows = [
            "111111100011101111111",
            "100000101110101000001",
            "101110100011101011101",
            "101110101100101011101",
            "101110100100101011101",
            "100000101001001000001",
            "111111101010101111111",
            "000000000100000000000",
            "111110111001010101010",
            "100011001010110011101",
            "110110101010111001110",
            "011001011001110101100",
            "001111101000101100001",
            "000000001100011111000",
            "111111101000111100110",
            "100000100100110101110",
            "101110101011111010011",
            "101110101110000111000",
            "101110101001101100100",
            "100000101110110011100",
            "111111101101001010010",
        ];
        let (size, modules) = encode_qr_matrix(b"Hello, world!").unwrap();
        assert_eq!(size, 21);
        let expected: Vec<bool> = rows
            .iter()
            .flat_map(|row| row.bytes().map(|b| b == b'1'))
            .collect();
        assert_eq!(modules, expected);
    }

    #[test]
    fn all_versions_match_reference_matrices_and_exercise_all_masks() {
        // FNV-1a hashes of Nayuki's byte-mode, level L matrices with automatic
        // masking and no ECC boosting, for the deterministic payloads below.
        let expected: [u64; 28] = [
            0x5F45E54D81FF15A5,
            0x25584A560616FF0B,
            0x75F3EC95FBED4F99,
            0x96620747DBD48D73,
            0xA4C1146BA8B0960D,
            0x4F5977A8BA40DE71,
            0xF974256206B45154,
            0xAAAE4B0A3417907D,
            0xF05DE52C2E1661C6,
            0x48E009568EFA3E05,
            0xC14F2B77030A2C25,
            0x677ADE88B9AEBAB0,
            0xE1CB3B60A90B0E85,
            0xAFACE9FD1C3B8095,
            0x8275B1C14B912712,
            0xFE76CB9AF6ECB1DA,
            0xCC78249DBF96EB41,
            0x9ADCB40422A61A90,
            0x2472678D948A787B,
            0xBEA3E01024FAD24B,
            0x9FE3514D67F4846B,
            0x56C984E06236F468,
            0x48822CF4E5220C37,
            0x697998650C6BA656,
            0x463067057B73B218,
            0x9F564C024A35CF1D,
            0x3F0F2BAB5A59C308,
            0x5B0B5CA07CF784B0,
        ];
        let mut masks = 0;
        for (index, &capacity) in BYTE_CAPACITIES.iter().enumerate() {
            let version = index + 1;
            let mut state = 0x0001_8004 ^ version as u32;
            let data: Vec<u8> = (0..capacity)
                .map(|_| {
                    state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (state >> 24) as u8
                })
                .collect();
            let (size, modules) = encode_qr_matrix(&data).unwrap();
            let hash = modules
                .iter()
                .fold(0xCBF2_9CE4_8422_2325_u64, |hash, &dark| {
                    (hash ^ u64::from(dark)).wrapping_mul(0x0100_0000_01B3)
                });
            assert_eq!(hash, expected[index], "version {version}");
            let masked = (10..13).fold(0, |bits, bit| {
                bits | (usize::from(modules[(size - 15 + bit) * size + 8]) << (bit - 10))
            });
            let mask = masked ^ ((0x5412 >> 10) & 7);
            masks |= 1 << mask;
        }
        assert_eq!(masks, 0xFF);
    }

    #[test]
    fn version_boundaries_cover_all_28_versions() {
        for (index, &capacity) in BYTE_CAPACITIES.iter().enumerate() {
            let minimum = if index == 0 {
                1
            } else {
                BYTE_CAPACITIES[index - 1] + 1
            };
            for length in [minimum, capacity] {
                let (size, modules) = encode_qr_matrix(&vec![b'x'; length]).unwrap();
                assert_eq!(size, 21 + index * 4, "payload length {length}");
                assert_eq!(modules.len(), size * size);
                assert!(modules[(size - 8) * size + 8], "fixed dark module");
            }
        }
        assert!(encode_qr_matrix(&vec![0; 1529]).is_none());
        assert!(encode_qr_matrix(&vec![0; 1531]).is_none());
        assert!(encode_qr_matrix(&[]).is_none());
    }

    #[test]
    fn byte_mode_headers_terminator_and_padding() {
        let bytes = encode_data(b"A", 1);
        assert_eq!(&bytes[..5], &[0x40, 0x14, 0x10, 0xEC, 0x11]);
        assert_eq!(bytes.len(), 19);
        assert_eq!(&bytes[17..], &[0xEC, 0x11]);

        let bytes = encode_data(&[b'x'; 230], 9);
        assert_eq!(&bytes[..2], &[0x4E, 0x67]);
        for (version, length) in [(10, 271), (11, 300), (28, 1500)] {
            let bytes = encode_data(&vec![b'x'; length], version);
            assert_eq!(bytes[0] >> 4, 0b0100);
            let count = (usize::from(bytes[0] & 0x0F) << 12)
                | (usize::from(bytes[1]) << 4)
                | usize::from(bytes[2] >> 4);
            assert_eq!(count, length);
            assert_eq!(bytes.len(), data_capacity(version));
        }
    }

    #[test]
    fn reed_solomon_matches_known_codewords() {
        assert_eq!(gf_mul(0x80, 2), 0x1D);
        assert_eq!(gf_mul(0x53, 0), 0);
        assert_eq!(gf_mul(0x53, 1), 0x53);
        let data = [
            32, 91, 11, 120, 209, 114, 220, 77, 67, 64, 236, 17, 236, 17, 236, 17,
        ];
        let parity = rs_remainder(&data, &rs_generator(10));
        assert_eq!(parity, [196, 35, 39, 119, 235, 215, 231, 226, 93, 23]);
        let mut root = 1;
        for _ in 0..10 {
            let value = data
                .iter()
                .chain(&parity)
                .fold(0, |value, &coefficient| gf_mul(value, root) ^ coefficient);
            assert_eq!(value, 0, "nonzero Reed-Solomon syndrome");
            root = gf_mul(root, 2);
        }
    }

    #[test]
    fn v10_interleaves_both_block_groups() {
        let data: Vec<u8> = (0..274).map(|value| value as u8).collect();
        let result = interleave(&data, 10);
        assert_eq!(result.len(), 346);
        assert_eq!(&result[..8], &[0, 68, 136, 205, 1, 69, 137, 206]);
        assert_eq!(&result[272..274], &[204, 17]);
        let generator = rs_generator(18);
        let parity: Vec<Vec<u8>> = [(0, 68), (68, 136), (136, 205), (205, 274)]
            .iter()
            .map(|&(start, end)| rs_remainder(&data[start..end], &generator))
            .collect();
        for column in 0..18 {
            for block in 0..4 {
                assert_eq!(result[274 + column * 4 + block], parity[block][column]);
            }
        }
    }

    #[test]
    fn format_bch_and_both_copies_match_level_l_table() {
        let expected = [
            0x77C4, 0x72F3, 0x7DAA, 0x789D, 0x662F, 0x6318, 0x6C41, 0x6976,
        ];
        let mut matrix = Matrix::new(1);
        for (mask, &bits) in expected.iter().enumerate() {
            matrix.draw_format(mask);
            assert_eq!(bch_code(8 | mask, 0x537, 10) ^ 0x5412, bits);
            let positions = [
                (8, 0),
                (8, 1),
                (8, 2),
                (8, 3),
                (8, 4),
                (8, 5),
                (8, 7),
                (8, 8),
                (7, 8),
                (5, 8),
                (4, 8),
                (3, 8),
                (2, 8),
                (1, 8),
                (0, 8),
            ];
            for (bit, &(x, y)) in positions.iter().enumerate() {
                assert_eq!(matrix.modules[y * 21 + x], bits >> bit & 1 != 0);
                let (x, y) = if bit < 8 { (20 - bit, 8) } else { (8, 6 + bit) };
                assert_eq!(matrix.modules[y * 21 + x], bits >> bit & 1 != 0);
            }
            assert!(matrix.modules[13 * 21 + 8]);
        }
    }

    #[test]
    fn version_information_survives_data_and_masking() {
        for (length, version, expected) in
            [(135, 7, 0x07C94), (231, 10, 0x0A4D3), (1500, 28, 0x1CC1A)]
        {
            let (size, modules) = encode_qr_matrix(&vec![b'x'; length]).unwrap();
            assert_eq!(size, version * 4 + 17);
            for bit in 0..18 {
                let x = size - 11 + bit % 3;
                let y = bit / 3;
                assert_eq!(modules[y * size + x], expected >> bit & 1 != 0);
                assert_eq!(modules[x * size + y], expected >> bit & 1 != 0);
            }
        }
    }

    #[test]
    fn finder_corners_separators_and_timing_are_preserved() {
        for length in [1, 18, 135, 231, 1500] {
            let (size, modules) = encode_qr_matrix(&vec![b'x'; length]).unwrap();
            for (left, top) in [(0, 0), (size - 7, 0), (0, size - 7)] {
                for y in 0..7 {
                    for x in 0..7 {
                        let dark = x == 0
                            || x == 6
                            || y == 0
                            || y == 6
                            || ((2..=4).contains(&x) && (2..=4).contains(&y));
                        assert_eq!(modules[(top + y) * size + left + x], dark);
                    }
                }
            }
            for i in 0..8 {
                for (x, y) in [
                    (i, 7),
                    (7, i),
                    (size - 8 + i, 7),
                    (size - 8, i),
                    (i, size - 8),
                    (7, size - 8 + i),
                ] {
                    assert!(!modules[y * size + x], "separator at ({x}, {y})");
                }
            }
            for coordinate in 8..size - 8 {
                assert_eq!(modules[6 * size + coordinate], coordinate % 2 == 0);
                assert_eq!(modules[coordinate * size + 6], coordinate % 2 == 0);
            }
        }
    }

    #[test]
    fn alignment_patterns_include_centers_on_timing_lines() {
        for version in 2..=28 {
            let matrix = Matrix::new(version);
            let centers = ALIGNMENT_CENTERS[version - 1];
            for (row, &cy) in centers.iter().enumerate() {
                for (column, &cx) in centers.iter().enumerate() {
                    if (row == 0 && (column == 0 || column == centers.len() - 1))
                        || (row == centers.len() - 1 && column == 0)
                    {
                        continue;
                    }
                    for y in cy - 2..=cy + 2 {
                        for x in cx - 2..=cx + 2 {
                            let index = y * matrix.size + x;
                            assert!(matrix.function[index]);
                            assert_eq!(
                                matrix.modules[index],
                                x.abs_diff(cx).max(y.abs_diff(cy)) != 1
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn penalties_cover_runs_finder_ratios_squares_and_balance() {
        assert_eq!(line_penalty([false; 5].into_iter(), 5), 3);
        assert_eq!(line_penalty([false; 6].into_iter(), 6), 4);
        let pattern = [true, false, true, true, true, false, true];
        assert_eq!(line_penalty(pattern.into_iter(), 7), 80);
        let runs = [2, 2, 2, 2, 6, 2, 2, 8, 2];
        let scaled: Vec<bool> = runs
            .iter()
            .enumerate()
            .flat_map(|(index, &len)| std::iter::repeat_n(index % 2 == 0, len))
            .collect();
        assert_eq!(line_penalty(scaled.iter().copied(), scaled.len()), 50);
        let matrix = Matrix {
            size: 5,
            modules: vec![false; 25],
            function: vec![false; 25],
        };
        assert_eq!(matrix.penalty(), 178); // 30 runs + 48 squares + 100 balance.
    }

    #[test]
    fn gp1_payload_and_text_byte_limits() {
        let text = format!("GP1:{}", "a".repeat(1396));
        let (size, _) = encode_qr_matrix(text.as_bytes()).unwrap();
        assert_eq!(text.len(), 1400);
        assert_eq!(size, 125); // Version 27.
        let image = encode_qr_rgba(&text, 400).unwrap();
        assert_eq!((image.width, image.height), (399, 399));
        assert_eq!(image.rgba.len(), 399 * 399 * 4);
        assert!(encode_qr_rgba(&"a".repeat(1500), 160).is_some());
        assert!(encode_qr_rgba(&"a".repeat(1501), 160).is_none());
        assert!(encode_qr_rgba(&"é".repeat(750), 160).is_some());
        assert!(encode_qr_rgba(&"é".repeat(751), 160).is_none());
        assert!(encode_qr_rgba("", 160).is_none());
        assert!(encode_qr_rgba("x", u32::MAX).is_none());
    }

    #[test]
    fn rgba_pixels_match_integer_scaled_matrix_and_white_quiet_zone() {
        let (size, modules) = encode_qr_matrix(b"GP1:test").unwrap();
        for max_px in [0, 28, 29, 58, 100] {
            let image = encode_qr_rgba("GP1:test", max_px).unwrap();
            let scale = (max_px as usize / (size + 8)).max(1);
            let side = (size + 8) * scale;
            assert_eq!(image.width as usize, side);
            assert_eq!(image.height, image.width);
            assert_eq!(image.rgba.len(), side * side * 4);
            for y in 0..side {
                for x in 0..side {
                    let mx = x / scale;
                    let my = y / scale;
                    let dark = (4..size + 4).contains(&mx)
                        && (4..size + 4).contains(&my)
                        && modules[(my - 4) * size + mx - 4];
                    let expected = if dark { [11, 14, 23, 255] } else { [255; 4] };
                    let start = (y * side + x) * 4;
                    assert_eq!(&image.rgba[start..start + 4], &expected);
                }
            }
        }
    }
}
