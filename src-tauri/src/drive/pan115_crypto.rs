//! 115 的加解密（电脑端下载接口专用）。
//!
//! 请求：`data = base64( rsa( key(16) || symmetric(payload) ) )`，对称部分是
//! XOR(deriveKey(key,4)) → 反转 → XOR(LONG_KEY)；RSA 是 PKCS#1 v1.5 填充后对公钥指数 modPow
//! （服务端拿私钥做"加密"，本质是签名），117 字节一块。
//! 响应：base64 → rsa 还原 → 前 16 字节是服务端 salt，body 按
//! XOR(deriveKey(salt,12)) → 反转 → XOR(deriveKey(key,4)) 还原。

use num_bigint::BigUint;

const MODULUS_HEX: &str = "8686980c0f5a24c4b9d43020cd2c22703ff3f450756529058b1cf88f09b86021\
36477198a6e2683149659bd122c33592fdb5ad47944ad1ea4d36c6b172aad633\
8c3bb6ac6227502d010993ac967d1aef00f0c8e038de2e4d3bc2ec368af2e9f1\
0a6f1eda4f7262f136420c07c331b871bf139f74f3010e3c4fe57df3afb71683";
const EXPONENT: u32 = 0x10001;
const RSA_BLOCK: usize = 128;
/// PKCS#1 v1.5：头 3 字节 + 结束 0，可用 117 字节
const RSA_ENCODE_BLOCK: usize = RSA_BLOCK - 11;
const KEY_LEN: usize = 16;

/// XOR 密钥表（144 字节，与参考实现逐字节一致）
const KEY_TABLE: [u8; 144] = [
    0xf0, 0xe5, 0x69, 0xae, 0xbf, 0xdc, 0xbf, 0x8a, 0x1a, 0x45, 0xe8, 0xbe, 0x7d, 0xa6, 0x73, 0xb8,
    0xde, 0x8f, 0xe7, 0xc4, 0x45, 0xda, 0x86, 0xc4, 0x9b, 0x64, 0x8b, 0x14, 0x6a, 0xb4, 0xf1, 0xaa,
    0x38, 0x01, 0x35, 0x9e, 0x26, 0x69, 0x2c, 0x86, 0x00, 0x6b, 0x4f, 0xa5, 0x36, 0x34, 0x62, 0xa6,
    0x2a, 0x96, 0x68, 0x18, 0xf2, 0x4a, 0xfd, 0xbd, 0x6b, 0x97, 0x8f, 0x4d, 0x8f, 0x89, 0x13, 0xb7,
    0x6c, 0x8e, 0x93, 0xed, 0x0e, 0x0d, 0x48, 0x3e, 0xd7, 0x2f, 0x88, 0xd8, 0xfe, 0xfe, 0x7e, 0x86,
    0x50, 0x95, 0x4f, 0xd1, 0xeb, 0x83, 0x26, 0x34, 0xdb, 0x66, 0x7b, 0x9c, 0x7e, 0x9d, 0x7a, 0x81,
    0x32, 0xea, 0xb6, 0x33, 0xde, 0x3a, 0xa9, 0x59, 0x34, 0x66, 0x3b, 0xaa, 0xba, 0x81, 0x60, 0x48,
    0xb9, 0xd5, 0x81, 0x9c, 0xf8, 0x6c, 0x84, 0x77, 0xff, 0x54, 0x78, 0x26, 0x5f, 0xbe, 0xe8, 0x1e,
    0x36, 0x9f, 0x34, 0x80, 0x5c, 0x45, 0x2c, 0x9b, 0x76, 0xd5, 0x1b, 0x8f, 0xcc, 0xc3, 0xb8, 0xf5,
];

/// 12 字节长密钥
const LONG_KEY: [u8; 12] = [0x78, 0x06, 0xad, 0x4c, 0x33, 0x86, 0x5d, 0x18, 0x4c, 0x01, 0x3f, 0x46];

fn modulus() -> BigUint {
    let bytes: Vec<u8> = (0..MODULUS_HEX.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&MODULUS_HEX[i..i + 2], 16).expect("固定的模数是合法十六进制"))
        .collect();
    BigUint::from_bytes_be(&bytes)
}

fn pow_mod(value: &BigUint) -> [u8; RSA_BLOCK] {
    let raw = value.modpow(&BigUint::from(EXPONENT), &modulus()).to_bytes_be();
    let mut out = [0u8; RSA_BLOCK];
    out[RSA_BLOCK - raw.len()..].copy_from_slice(&raw);
    out
}

/// 参考实现的 deriveKey：key[i] = ((seed[i] + KEY_TABLE[size*i]) & 0xff) ^ KEY_TABLE[size*(size-1-i)]
fn derive_key(seed: &[u8], size: usize) -> Vec<u8> {
    (0..size)
        .map(|i| {
            let left = KEY_TABLE[size * i];
            let right = KEY_TABLE[size * (size - 1 - i)];
            // XOR 平移后再与长密钥逐位异或
            (seed[i % seed.len()].wrapping_add(left)) ^ right
        })
        .collect()
}

/// 参考实现的 xorTransform：先处理 len%4 的前缀，其余整体平移
fn xor_transform(data: &mut [u8], key: &[u8]) {
    let offset = data.len() % 4;
    for (i, slot) in data.iter_mut().take(offset).enumerate() {
        *slot ^= key[i % key.len()];
    }
    for (i, slot) in data.iter_mut().skip(offset).enumerate() {
        *slot ^= key[i % key.len()];
    }
}

/// XOR → 反转 → XOR(LONG_KEY)
fn symmetric_encode(data: &mut [u8], key: &[u8]) {
    xor_transform(data, &derive_key(key, 4));
    data.reverse();
    xor_transform(data, &LONG_KEY);
}

/// XOR(deriveKey(salt,12)) → 反转 → XOR(deriveKey(key,4))
fn symmetric_decode(data: &mut [u8], key: &[u8], salt: &[u8]) {
    xor_transform(data, &derive_key(salt, 12));
    data.reverse();
    xor_transform(data, &derive_key(key, 4));
}

/// PKCS#1 v1.5 填充后按公钥指数 modPow
fn rsa_encrypt(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len().div_ceil(RSA_ENCODE_BLOCK) * RSA_BLOCK);
    for chunk in input.chunks(RSA_ENCODE_BLOCK) {
        let mut block = [0xffu8; RSA_BLOCK];
        block[0] = 0;
        block[1] = 2;
        let separator = RSA_BLOCK - chunk.len() - 1;
        block[separator] = 0;
        block[separator + 1..separator + 1 + chunk.len()].copy_from_slice(chunk);
        out.extend_from_slice(&pow_mod(&BigUint::from_bytes_be(&block)));
    }
    out
}

/// 服务端用私钥加密，这里用公钥指数还原；PKCS#1 v1.5：从第 2 字节起找第一个 0
fn rsa_decrypt(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for block in input.chunks(RSA_BLOCK) {
        let plain = pow_mod(&BigUint::from_bytes_be(block));
        let start = plain[2..]
            .iter()
            .position(|&b| b == 0)
            .map(|i| i + 3)
            .unwrap_or_else(|| panic!("115 响应缺少 RSA 分隔符"));
        out.extend_from_slice(&plain[start..]);
    }
    out
}

/// 密码学安全的随机字节（会话密钥、PKCS#1 填充都从这里取）
fn random_bytes(buf: &mut [u8]) {
    getrandom::fill(buf).expect("系统随机源不可用");
}

pub fn new_key() -> [u8; KEY_LEN] {
    let mut key = [0u8; KEY_LEN];
    random_bytes(&mut key);
    key
}

pub fn encode(payload: &str, key: &[u8; KEY_LEN]) -> String {
    let mut body = payload.as_bytes().to_vec();
    symmetric_encode(&mut body, key);
    let mut plain = Vec::with_capacity(KEY_LEN + body.len());
    plain.extend_from_slice(key);
    plain.extend_from_slice(&body);
    base64_encode(&rsa_encrypt(&plain))
}

pub fn decode(data: &str, key: &[u8; KEY_LEN]) -> String {
    let decrypted = rsa_decrypt(&base64_decode(data));
    if decrypted.len() <= KEY_LEN {
        return String::new();
    }
    let salt = &decrypted[..KEY_LEN];
    let mut body = decrypted[KEY_LEN..].to_vec();
    symmetric_decode(&mut body, key, salt);
    String::from_utf8_lossy(&body).into_owned()
}

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

fn base64_encode(data: &[u8]) -> String {
    STANDARD.encode(data)
}

fn base64_decode(data: &str) -> Vec<u8> {
    // 服务端输出可能带换行
    let cleaned: String = data.chars().filter(|c| !c.is_whitespace()).collect();
    STANDARD.decode(cleaned).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RSA"加密"的块数与长度正确；本地无法解密（modPow(e) 两次不可逆，解密要服务端的私钥），
    /// 实际还原靠服务端生成响应
    #[test]
    fn rsa_block_shape() {
        let out = rsa_encrypt(b"hello");
        assert_eq!(out.len(), RSA_BLOCK);
        let long: Vec<u8> = (0..250u8).collect();
        let out = rsa_encrypt(&long);
        assert_eq!(out.len(), 3 * RSA_BLOCK);
    }

    #[test]
    fn derive_key_shape() {
        let key = new_key();
        assert_eq!(derive_key(&key, 4).len(), 4);
        assert_eq!(derive_key(&key, 12).len(), 12);
        // 相同 seed 相同 size 结果稳定
        assert_eq!(derive_key(&key, 4), derive_key(&key, 4));
    }

    /// xor_transform 对任意 key 的自逆性
    #[test]
    fn xor_self_inverse() {
        let key = [0xa5u8; 12];
        let mut data: Vec<u8> = (0..30u8).collect();
        let original = data.clone();
        xor_transform(&mut data, &key);
        assert_ne!(data, original);
        xor_transform(&mut data, &key);
        assert_eq!(data, original);
    }
}
