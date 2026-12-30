//! 上传接口的加密、签名和应答解密。
//!
//! SPDX-License-Identifier: GPL-3.0-only
//! 协议和常量移植自 p115cipher 0.0.6（作者 ChenyangGao，GPLv3，
//! https://github.com/ChenyangGao/p115client）。`tools/p115_answers.py` 用 p115cipher 出题来核对。

use aes::Aes128;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use md5::Md5;
use sha1::{Digest, Sha1};

const AES_KEY: [u8; 16] = *b"\xfb\x1a\x19\xd6R\xf5\xaa\xf7\xbce\x1d\x0fi\xbfB/";
const AES_IV: [u8; 16] = *b"i\xbfB/I\x96\x05P\xa0\xadD\xec4F\xcbL";
const PUBKEY: &[u8; 30] =
    b"\x1d\x03\x0e\x80\xa1x\xdc\xee\xce\xcd\xa3w\xde\x12\x8d\x8e\xd9\xdd\xcfU\xaea\xedF\xea\x12\x1a\x1c\xfc\x81";
const CRC_SALT: &[u8] = b"^j>WD3Kr?J2gLFjD4W2y@";
const MD5_SALT: &[u8] = b"Qclm8MGWUv59TnrR0XPg";
/// 应答里每个 LZ4 块解开后的最大长度
const LZ4_BLOCK: usize = 0x2000;

pub fn hex(bytes: impl AsRef<[u8]>) -> String {
    bytes.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn encrypt(data: &[u8]) -> Vec<u8> {
    let mut buf = data.to_vec();
    // 刚好是 16 的倍数时一个字节也不补，与标准 PKCS7 不同
    let pad = buf.len().wrapping_neg() & 15;
    buf.resize(buf.len() + pad, pad as u8);
    let len = buf.len();
    cbc::Encryptor::<Aes128>::new(&AES_KEY.into(), &AES_IV.into())
        .encrypt_padded::<NoPadding>(&mut buf, len)
        .expect("长度已补成 16 的倍数");
    buf
}

/// 解密应答：AES 解开后是一串「2 字节长度 + LZ4 块」。
///
/// 115 在密文后面还带 12 字节，凑不满 16 字节的零头要丢掉。
pub fn decrypt(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut plain = data[..data.len() & !15].to_vec();
    cbc::Decryptor::<Aes128>::new(&AES_KEY.into(), &AES_IV.into())
        .decrypt_padded::<NoPadding>(&mut plain)
        .expect("长度已截成 16 的倍数");
    let mut rest = unpad(&plain);
    let mut out = Vec::new();
    while rest.len() > 2 {
        let len = usize::from(u16::from_le_bytes([rest[0], rest[1]]));
        if len == 0 {
            break;
        }
        let block = rest.get(2..2 + len).ok_or("应答不完整")?;
        let mut buf = [0u8; LZ4_BLOCK];
        let n = lz4_flex::block::decompress_into(block, &mut buf)
            .map_err(|e| format!("应答解压失败：{e}"))?;
        out.extend_from_slice(&buf[..n]);
        rest = &rest[2 + len..];
    }
    Ok(out)
}

fn unpad(data: &[u8]) -> &[u8] {
    let pad = usize::from(data.last().copied().unwrap_or(0));
    if (1..16).contains(&pad)
        && data[data.len() - pad..]
            .iter()
            .all(|b| usize::from(*b) == pad)
    {
        &data[..data.len() - pad]
    } else {
        data
    }
}

/// 请求地址里的 `k_ec` 参数：公钥加时间戳。
fn key_token(timestamp: u32) -> String {
    let mut t = PUBKEY[..15].to_vec();
    t.extend(b"\x00s\x00\x00\x00");
    t.extend(timestamp.to_le_bytes());
    t.extend(&PUBKEY[15..]);
    t.extend(b"\x00\x01\x00\x00\x00");
    let mut crc = crc32fast::Hasher::new();
    crc.update(CRC_SALT);
    crc.update(&t);
    t.extend(crc.finalize().to_le_bytes());
    BASE64.encode(t)
}

/// 放进网址里的值，等于 Python 的 `urllib.parse.quote`：`/` 不转义，空格是 `%20`。
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"_.-~/".contains(&b) {
            out.push(b.into());
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 表单里的值，等于 Python 的 `quote_plus`。
fn quote_plus(s: &str) -> String {
    quote(s).replace("%20", "+").replace('/', "%2F")
}

/// 上传初始化要提交的内容。
#[derive(Clone, Debug, Default)]
pub struct UploadInit {
    pub user_id: String,
    pub user_key: String,
    pub app_version: String,
    pub file_name: String,
    /// 大写的 SHA1
    pub file_id: String,
    pub file_size: u64,
    pub target: String,
    pub sign_key: String,
    pub sign_val: String,
}

impl UploadInit {
    /// 签名并加密，返回 (`k_ec` 参数, 请求正文)。
    pub fn seal(&self, timestamp: u32) -> (String, Vec<u8>) {
        (
            key_token(timestamp),
            encrypt(self.form(timestamp).as_bytes()),
        )
    }

    fn form(&self, timestamp: u32) -> String {
        let (size, t) = (self.file_size.to_string(), timestamp.to_string());

        let inner = Sha1::digest(format!("{}{}{}0", self.user_id, self.file_id, self.target));
        let sig = Sha1::digest(format!("{}{}000000", self.user_key, hex(inner)));

        let mut token = Md5::new();
        token.update(MD5_SALT);
        for part in [
            &self.file_id,
            &size,
            &self.sign_key,
            &self.sign_val,
            &self.user_id,
            &t,
        ] {
            token.update(part);
        }
        token.update(hex(Md5::digest(&self.user_id)));
        token.update(&self.app_version);

        // 按参数名排序；空值和 0 不提交
        let mut fields = vec![
            ("appversion", self.app_version.clone()),
            ("fileid", self.file_id.clone()),
            ("filename", self.file_name.clone()),
            ("filesize", size),
            ("sig", hex(sig).to_uppercase()),
            ("sign_key", self.sign_key.clone()),
            ("sign_val", self.sign_val.clone()),
            ("t", t),
            ("target", self.target.clone()),
            ("token", hex(token.finalize())),
            ("topupload", "true".into()),
            ("userid", self.user_id.clone()),
            ("userkey", self.user_key.clone()),
        ];
        fields.retain(|(k, v)| !v.is_empty() && (*k != "filesize" || v != "0"));
        let pairs: Vec<_> = fields
            .iter()
            .map(|(k, v)| format!("{k}={}", quote_plus(v)))
            .collect();
        pairs.join("&")
    }
}
