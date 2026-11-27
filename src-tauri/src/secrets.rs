//! 网盘凭据存放在系统凭据管理器（Windows 凭据管理器 / macOS 钥匙串 / Secret Service），
//! 每个账号一条，内容是 JSON 序列化的键值表。
//!
//! Windows 凭据管理器单条最多 2560 字节（按 UTF-16 存，约 1280 个字符），
//! 百度网盘的完整 Cookie 会超出，所以过长的内容拆成多条：
//! 主条目写 "chunked:{n}"，内容依次存在 "{账号}#1" … "{账号}#n"。

use std::collections::BTreeMap;

use keyring::Entry;

use crate::error::{AppError, Result};

/// 键名与前端 DRIVE_KINDS 的凭据字段 key 一致，驱动也可以写入自己的字段（如设备密钥）。
pub type Credentials = BTreeMap<String, String>;

const SERVICE: &str = "allpan";
const CHUNKED_PREFIX: &str = "chunked:";
/// 每条最多多少个 UTF-16 码元，留出余量
const CHUNK_UNITS: usize = 1200;
/// 拆分条数上限，防止主条目被改坏时读出巨大的数字
const MAX_CHUNKS: usize = 64;

fn entry(account_id: &str) -> Result<Entry> {
    Ok(Entry::new(SERVICE, account_id)?)
}

fn chunk_entry(account_id: &str, index: usize) -> Result<Entry> {
    entry(&format!("{account_id}#{index}"))
}

fn read(entry: &Entry) -> Result<Option<String>> {
    match entry.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn remove(entry: &Entry) -> Result<()> {
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// 主条目记录的拆分条数；None 表示没有拆分
fn chunk_count(head: &str) -> Result<Option<usize>> {
    let Some(n) = head.strip_prefix(CHUNKED_PREFIX) else {
        return Ok(None);
    };
    match n.parse::<usize>() {
        Ok(n) if (1..=MAX_CHUNKS).contains(&n) => Ok(Some(n)),
        _ => Err(AppError::Internal("保存的凭据已损坏，请重新添加网盘".into())),
    }
}

/// 按 UTF-16 长度切分，不会把一个字符拆到两段里
fn split_chunks(value: &str, max_units: usize) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for c in value.chars() {
        let len = c.len_utf16();
        if units + len > max_units {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(c);
        units += len;
    }
    if !current.is_empty() || chunks.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn remove_chunks(account_id: &str, count: usize) -> Result<()> {
    for index in 1..=count {
        remove(&chunk_entry(account_id, index)?)?;
    }
    Ok(())
}

pub fn load(account_id: &str) -> Result<Credentials> {
    let Some(head) = read(&entry(account_id)?)? else {
        return Err(AppError::Auth("找不到保存的凭据，请重新添加网盘".into()));
    };
    let json = match chunk_count(&head)? {
        None => head,
        Some(count) => {
            let mut json = String::new();
            for index in 1..=count {
                let part = read(&chunk_entry(account_id, index)?)?
                    .ok_or_else(|| AppError::Auth("保存的凭据不完整，请重新添加网盘".into()))?;
                json.push_str(&part);
            }
            json
        }
    };
    Ok(serde_json::from_str(&json)?)
}

pub fn save(account_id: &str, credentials: &Credentials) -> Result<()> {
    let json = serde_json::to_string(credentials)?;
    let head = entry(account_id)?;
    // 上次拆成了几条；新内容条数更少时要把多出来的删掉
    let previous = read(&head)?.and_then(|h| chunk_count(&h).ok().flatten()).unwrap_or(0);
    let chunks = split_chunks(&json, CHUNK_UNITS);
    if chunks.len() == 1 {
        head.set_password(&json)?;
        return remove_chunks(account_id, previous);
    }
    if chunks.len() > MAX_CHUNKS {
        return Err(AppError::Invalid("凭据内容过长，无法保存".into()));
    }
    // 先写各段再写主条目，写到一半失败时主条目仍指向旧内容或旧格式
    for (i, chunk) in chunks.iter().enumerate() {
        chunk_entry(account_id, i + 1)?.set_password(chunk)?;
    }
    head.set_password(&format!("{CHUNKED_PREFIX}{}", chunks.len()))?;
    for index in chunks.len() + 1..=previous {
        remove(&chunk_entry(account_id, index)?)?;
    }
    Ok(())
}

pub fn delete(account_id: &str) -> Result<()> {
    let head = entry(account_id)?;
    // 主条目损坏时也尽量把分段清掉
    let count = match read(&head)? {
        Some(h) => chunk_count(&h).unwrap_or(Some(MAX_CHUNKS)).unwrap_or(0),
        None => 0,
    };
    remove_chunks(account_id, count)?;
    remove(&head)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_by_utf16_units() {
        assert_eq!(split_chunks("", 4), vec![String::new()]);
        assert_eq!(split_chunks("abcdef", 4), vec!["abcd", "ef"]);
        assert_eq!(split_chunks("abcd", 4), vec!["abcd"]);
        // "😀" 占 2 个码元，不能被拆开
        let parts = split_chunks("abc😀d", 4);
        assert_eq!(parts, vec!["abc", "😀d"]);
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 4));
        let long = "中".repeat(3000);
        let parts = split_chunks(&long, CHUNK_UNITS);
        assert_eq!(parts.concat(), long);
        assert!(parts.iter().all(|p| p.encode_utf16().count() * 2 <= 2560));
    }

    #[test]
    fn chunk_header() {
        assert_eq!(chunk_count(r#"{"cookie":"x"}"#).unwrap(), None);
        assert_eq!(chunk_count("chunked:3").unwrap(), Some(3));
        assert!(chunk_count("chunked:0").is_err());
        assert!(chunk_count("chunked:abc").is_err());
        assert!(chunk_count("chunked:100000").is_err());
    }
}
