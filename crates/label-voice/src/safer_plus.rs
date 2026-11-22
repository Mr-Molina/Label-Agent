//! Bluetooth Classic `SAFER+` (`Ar` / `Ar'`) and `E1` authentication cipher.
//!
//! Implements Bluetooth Core Specification Vol 2, Part H, Section E.1
//! (`SAFER+` 8-round block transform, `Ar` / non-invertible `Ar'`, and `E1`
//! challenge-response hash producing `SRES(4B) || ACO(12B)`).

/// Pairwise byte indices that use XOR in step 1 and ADD in step 3.
const XOR_FIRST_INDICES: [usize; 8] = [0, 3, 4, 7, 8, 11, 12, 15];

/// Pairwise byte indices that use ADD in step 1 and XOR in step 3.
const ADD_FIRST_INDICES: [usize; 8] = [1, 2, 5, 6, 9, 10, 13, 14];

/// SAFER+ Armenian Shuffle permutation across the 16-byte block.
const ARMENIAN_SHUFFLE: [usize; 16] = [8, 11, 12, 15, 2, 1, 6, 5, 10, 9, 14, 13, 0, 7, 4, 3];

/// Builds the 256-entry `e(x) = 45^x mod 257` table (`45^128 mod 257 = 0`).
const fn build_exp_table() -> [u8; 256] {
    let mut table = [0_u8; 256];
    let mut val: u16 = 1;
    let mut i = 0;
    while i < 256 {
        table[i] = if val == 256 { 0 } else { val as u8 };
        val = (val * 45) % 257;
        i += 1;
    }
    table
}

/// Builds the inverse `l(x)` logarithm lookup table for `GF(257)`.
const fn build_log_table(exp: &[u8; 256]) -> [u8; 256] {
    let mut table = [0_u8; 256];
    let mut i = 0;
    while i < 256 {
        table[exp[i] as usize] = i as u8;
        i += 1;
    }
    table
}

/// Precomputed SAFER+ `e(x)` table (`45^x mod 257`).
const EXP_TABLE: [u8; 256] = build_exp_table();

/// Precomputed SAFER+ `l(x)` table (`log_45(x) mod 257`).
const LOG_TABLE: [u8; 256] = build_log_table(&EXP_TABLE);

/// Builds the 16 bias vectors `B[2..=17]` for SAFER+ 8-round key scheduling.
const fn build_bias_words() -> [[u8; 16]; 17] {
    let mut biases = [[0_u8; 16]; 17];
    let mut round_idx = 1;
    while round_idx < 17 {
        let one_based_i = round_idx + 1;
        let mut j = 0;
        while j < 16 {
            let arg = (17 * one_based_i + (j + 1)) % 256;
            let inner = EXP_TABLE[arg];
            biases[round_idx][j] = EXP_TABLE[inner as usize];
            j += 1;
        }
        round_idx += 1;
    }
    biases
}

/// Precomputed SAFER+ bias words `B[1..=17]` (index `0` unused for `K_1`).
const BIAS_WORDS: [[u8; 16]; 17] = build_bias_words();

/// Expands a 16-byte key into 17 16-byte SAFER+ round subkeys.
fn expand_subkeys(key: &[u8; 16]) -> [[u8; 16]; 17] {
    let mut reg = [0_u8; 17];
    let mut parity = 0_u8;
    for (idx, &byte) in key.iter().enumerate() {
        reg[idx] = byte;
        parity ^= byte;
    }
    reg[16] = parity;

    let mut subkeys = [[0_u8; 16]; 17];
    subkeys[0] = *key;

    for (round_idx, subkey) in subkeys.iter_mut().enumerate().skip(1) {
        for byte in &mut reg {
            *byte = byte.rotate_left(3);
        }
        for (j, slot) in subkey.iter_mut().enumerate() {
            let base = reg[(j + round_idx) % 17];
            *slot = base.wrapping_add(BIAS_WORDS[round_idx][j]);
        }
    }
    subkeys
}

/// Applies the 4-stage Pseudo-Hadamard Transform and Armenian Shuffle layer.
fn pht_linear_layer(block: &mut [u8; 16]) {
    for stage in 0..4 {
        for pair in 0..8 {
            let idx0 = pair * 2;
            let idx1 = idx0 + 1;
            let a = block[idx0];
            let b = block[idx1];
            block[idx0] = a.wrapping_mul(2).wrapping_add(b);
            block[idx1] = a.wrapping_add(b);
        }
        if stage < 3 {
            let prev = *block;
            for (dst_idx, &src_idx) in ARMENIAN_SHUFFLE.iter().enumerate() {
                block[dst_idx] = prev[src_idx];
            }
        }
    }
}

/// Runs the 8-round SAFER+ core transform (`Ar` or non-invertible `Ar'`).
fn run_safer_rounds(key: &[u8; 16], data: &[u8; 16], add_round1_to_round3: bool) -> [u8; 16] {
    let subkeys = expand_subkeys(key);
    let mut state = *data;
    let round1_input = *data;

    for round in 0..8 {
        if add_round1_to_round3 && round == 2 {
            for &idx in &XOR_FIRST_INDICES {
                state[idx] ^= round1_input[idx];
            }
            for &idx in &ADD_FIRST_INDICES {
                state[idx] = state[idx].wrapping_add(round1_input[idx]);
            }
        }

        let k_a = &subkeys[round * 2];
        let k_b = &subkeys[round * 2 + 1];

        for &idx in &XOR_FIRST_INDICES {
            state[idx] ^= k_a[idx];
            state[idx] = EXP_TABLE[state[idx] as usize];
            state[idx] = state[idx].wrapping_add(k_b[idx]);
        }
        for &idx in &ADD_FIRST_INDICES {
            state[idx] = state[idx].wrapping_add(k_a[idx]);
            state[idx] = LOG_TABLE[state[idx] as usize];
            state[idx] ^= k_b[idx];
        }

        pht_linear_layer(&mut state);
    }

    let k_out = &subkeys[16];
    for &idx in &XOR_FIRST_INDICES {
        state[idx] ^= k_out[idx];
    }
    for &idx in &ADD_FIRST_INDICES {
        state[idx] = state[idx].wrapping_add(k_out[idx]);
    }
    state
}

/// Computes the standard 8-round `SAFER+` block transform (`Ar`).
#[must_use]
pub fn safer_plus_ar(key: &[u8; 16], data: &[u8; 16]) -> [u8; 16] {
    run_safer_rounds(key, data, false)
}

/// Computes the non-invertible modified Bluetooth `SAFER+` transform (`Ar'`).
#[must_use]
pub fn safer_plus_ar_prime(key: &[u8; 16], data: &[u8; 16]) -> [u8; 16] {
    run_safer_rounds(key, data, true)
}

/// `Bluetooth` Core Spec Vol 2, Part H, Section 3.1 `E1` key offset constants.
const E1_OFFSET_C: [u8; 8] = [233, 229, 223, 193, 179, 167, 149, 131];

/// Derives the Bluetooth `E1` offset key `K~` from `key`.
fn derive_e1_offset_key(key: &[u8; 16]) -> [u8; 16] {
    let mut offset = [0_u8; 16];
    for (idx, &c_val) in E1_OFFSET_C.iter().enumerate() {
        if idx % 2 == 0 {
            offset[idx] = key[idx].wrapping_add(c_val);
            offset[idx + 8] = key[idx + 8] ^ c_val;
        } else {
            offset[idx] = key[idx] ^ c_val;
            offset[idx + 8] = key[idx + 8].wrapping_add(c_val);
        }
    }
    offset
}

/// Computes the 16-byte Bluetooth `E1` output (`SRES(4B) || ACO(12B)`).
#[must_use]
pub fn bluetooth_e1(key: &[u8; 16], rand: &[u8; 16], bdaddr: &[u8; 6]) -> [u8; 16] {
    let first = safer_plus_ar(key, rand);
    let mut mixed = [0_u8; 16];
    for idx in 0..16 {
        let expanded_addr = bdaddr[idx % 6];
        mixed[idx] = (first[idx] ^ rand[idx]).wrapping_add(expanded_addr);
    }
    let k_tilde = derive_e1_offset_key(key);
    safer_plus_ar_prime(&k_tilde, &mixed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safer_plus_tables_and_e1_structure() {
        // Verify GF(257) exp/log bijection (45^128 mod 257 = 256 -> 0).
        assert_eq!(EXP_TABLE[0], 1);
        assert_eq!(EXP_TABLE[1], 45);
        assert_eq!(EXP_TABLE[128], 0);
        assert_eq!(LOG_TABLE[0], 128);
        assert_eq!(LOG_TABLE[1], 0);
        for x in 0..=255_u8 {
            assert_eq!(EXP_TABLE[LOG_TABLE[x as usize] as usize], x);
            assert_eq!(LOG_TABLE[EXP_TABLE[x as usize] as usize], x);
        }

        let key = [0x06_u8; 16];
        let rand = [0x42_u8; 16];
        let addr = [0x11, 0x22, 0x33, 0x33, 0x22, 0x11];
        assert_ne!(safer_plus_ar(&key, &rand), safer_plus_ar_prime(&key, &rand));
        assert_eq!(
            bluetooth_e1(&key, &rand, &addr),
            bluetooth_e1(&key, &rand, &addr)
        );
        assert_ne!(
            bluetooth_e1(&key, &rand, &addr),
            bluetooth_e1(&key, &rand, &[0x11, 0x22, 0x33, 0x33, 0x22, 0x12])
        );
    }

    #[test]
    fn test_bluetooth_e1_spec_case2_vector() {
        let rand = [
            0xbc, 0x3f, 0x30, 0x68, 0x96, 0x47, 0xc8, 0xd7, 0xc5, 0xa0, 0x3c, 0xa8, 0x0a, 0x91,
            0xec, 0xeb,
        ];
        let bdaddr = [0x7c, 0xa8, 0x9b, 0x23, 0x3c, 0x2d];
        let key = [
            0x15, 0x9d, 0xd9, 0xf4, 0x3f, 0xc3, 0xd3, 0x28, 0xef, 0xba, 0x0c, 0xd8, 0xa8, 0x61,
            0xfa, 0x57,
        ];
        let expected = [
            0x8d, 0x52, 0x05, 0xc5, 0x3e, 0xd7, 0x5d, 0xf4, 0xab, 0xd9, 0xaf, 0x63, 0x8d, 0x14,
            0x4e, 0x94,
        ];
        assert_eq!(bluetooth_e1(&key, &rand, &bdaddr), expected);
    }

    #[test]
    fn test_bluetooth_e1_jieli_ae00_vector() {
        let key = [
            0x06, 0x77, 0x5f, 0x87, 0x91, 0x8d, 0xd4, 0x23, 0x00, 0x5d, 0xf1, 0xd8, 0xcf, 0x0c,
            0x14, 0x2b,
        ];
        let bdaddr = [0x11, 0x22, 0x33, 0x33, 0x22, 0x11];
        let rand = [
            0x4a, 0xec, 0x29, 0xcd, 0xba, 0xab, 0xf2, 0xfb, 0xe3, 0x46, 0x7c, 0xc2, 0x54, 0xf8,
            0x1b, 0xe8,
        ];
        let expected = [
            0xb3, 0x83, 0x3f, 0x20, 0x95, 0x34, 0xf7, 0x36, 0x81, 0xc0, 0xfe, 0xbe, 0xcb, 0x85,
            0x46, 0x6d,
        ];
        assert_eq!(bluetooth_e1(&key, &rand, &bdaddr), expected);
    }
}
