//! 百度安全验证（authwidget 短信流程）。
//!
//! 清空回收站这类敏感操作被风控拦下（errno 132）时，响应里带一次性挑战令牌 authtoken，
//! 驱动把它登记进来（save_challenge），命令层拿着它到 passport.baidu.com 走三步 JSONP
//! 协议（参数与顺序按网页端抓包原样保留，空参数也要带上）：
//!   getapi → bankcheck=1、type 空：询问账号可用的验证方式（返回绑定手机）
//!   send   → type=mobile：向绑定手机发送短信验证码
//!   check  → type=mobile + vcode：校验验证码；通过后重试原操作即可放行
//! 三步共用同一份 Cookie（BDUSS 必须在），passport 返回的 Set-Cookie 会滚进来保持会话连续。

use std::collections::{BTreeMap, HashSet};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use reqwest::{Client, header};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{AppError, Result};

const PASSPORT: &str = "https://passport.baidu.com";
const REFERER: &str = "https://pan.baidu.com/";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
                  Chrome/120.0.0.0 Safari/537.36";

#[derive(Clone)]
struct Challenge {
    authtoken: String,
    /// passport 调用用的 Cookie（BDUSS 必须在）；passport 的 Set-Cookie 滚进来
    cookies: BTreeMap<String, String>,
}

fn pending() -> &'static Mutex<BTreeMap<String, Challenge>> {
    static PENDING: OnceLock<Mutex<BTreeMap<String, Challenge>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// 已完成 sapi_auth 握手的账号：验证通过后、下次业务请求前要调一次
/// /api/report/user?action=sapi_auth 向业务后端登记，否则重试还会被 132 拦下
fn handshake_done() -> &'static Mutex<HashSet<String>> {
    static DONE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    DONE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// errno 132 响应里出现 authtoken 时由百度驱动调用，登记待完成的验证挑战；
/// 新挑战开启新一轮验证，之前的握手标记作废
pub fn save_challenge(account_id: &str, authtoken: &str, cookies: BTreeMap<String, String>) {
    pending()
        .lock()
        .expect("baidu verify lock")
        .insert(account_id.to_owned(), Challenge { authtoken: authtoken.to_owned(), cookies });
    handshake_done().lock().expect("baidu verify lock").remove(account_id);
}

/// 有已验证的会话且还没做 sapi_auth 握手时返回 true
pub fn handshake_pending(account_id: &str) -> bool {
    verified().lock().expect("baidu verify lock").contains_key(account_id)
        && !handshake_done().lock().expect("baidu verify lock").contains(account_id)
}

/// 握手完成后由驱动调用（无论成败，避免每次请求都重试握手）
pub fn mark_handshake_done(account_id: &str) {
    handshake_done().lock().expect("baidu verify lock").insert(account_id.to_owned());
}

/// 账号删除时清掉未完成的挑战
pub fn drop_challenge(account_id: &str) {
    pending().lock().expect("baidu verify lock").remove(account_id);
}

/// 校验通过后 passport 会话 Cookie 的登记表（敏感操作的放行凭证）
fn verified() -> &'static Mutex<BTreeMap<String, BTreeMap<String, String>>> {
    static VERIFIED: OnceLock<Mutex<BTreeMap<String, BTreeMap<String, String>>>> = OnceLock::new();
    VERIFIED.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// check 成功后由本模块调用，登记 passport 会话 Cookie
fn save_verified(account_id: &str, cookies: BTreeMap<String, String>) {
    verified().lock().expect("baidu verify lock").insert(account_id.to_owned(), cookies);
}

/// 驱动发请求时取走（并回 Cookie 头），没有则返回 None
pub fn verified_cookies(account_id: &str) -> Option<BTreeMap<String, String>> {
    verified().lock().expect("baidu verify lock").get(account_id).cloned()
}

/// 账号删除时清掉全部验证状态
pub fn drop_account(account_id: &str) {
    drop_challenge(account_id);
    verified().lock().expect("baidu verify lock").remove(account_id);
}

fn challenge_of(account_id: &str) -> Result<Challenge> {
    pending()
        .lock()
        .expect("baidu verify lock")
        .get(account_id)
        .cloned()
        .ok_or_else(|| AppError::Api("没有待完成的百度安全验证：请先触发一次删除操作".into()))
}

fn update(account_id: &str, challenge: &Challenge) {
    pending().lock().expect("baidu verify lock").insert(account_id.to_owned(), challenge.clone());
}

/// JSONP 回调名，网页端是 bd__cbs__ + 随机串；名字随意，关键是能包住响应
fn callback() -> String {
    format!("bd__cbs__{}", &Uuid::new_v4().simple().to_string()[..8])
}

/// passport 的 JSONP 是 JS 对象字面量：字符串用单引号（{"errno":'110000'}），serde 收不了。
/// 先把单引号字符串统一换成双引号（内容里的双引号要转义），双引号段原样保留
fn normalize_quotes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push('"');
                while let Some(&n) = chars.peek() {
                    chars.next();
                    out.push(n);
                    match n {
                        '\\' => {
                            if let Some(e) = chars.next() {
                                out.push(e);
                            }
                        }
                        '"' => break,
                        _ => {}
                    }
                }
            }
            '\'' => {
                out.push('"');
                while let Some(&n) = chars.peek() {
                    chars.next();
                    match n {
                        '\\' => {
                            out.push('\\');
                            if let Some(e) = chars.next() {
                                out.push(e);
                            }
                        }
                        '\'' => break,
                        '"' => {
                            out.push('\\');
                            out.push('"');
                        }
                        _ => out.push(n),
                    }
                }
                out.push('"');
            }
            _ => out.push(c),
        }
    }
    out
}

/// passport 字面量里带 JS 表达式："mobile":'177********' || '' —— || 链取第一个非空字面量，
/// 两两折叠反复执行直到没有 ||（官方 JS 是直接当对象求值的，这里模拟其求值结果）
fn collapse_or_chains(text: &str) -> String {
    static CHAIN: OnceLock<Regex> = OnceLock::new();
    let chain = CHAIN.get_or_init(|| {
        Regex::new(r"'((?:[^'\\]|\\.)*)'\s*\|\|\s*'((?:[^'\\]|\\.)*)'").expect("折叠正则")
    });
    let mut current = text.to_owned();
    loop {
        let next = chain
            .replace_all(&current, |caps: &regex::Captures| {
                let first = caps.get(1).map_or("", |m| m.as_str());
                let second = caps.get(2).map_or("", |m| m.as_str());
                if first.is_empty() { format!("'{second}'") } else { format!("'{first}'") }
            })
            .into_owned();
        if next == current {
            return current;
        }
        current = next;
    }
}

/// JSONP 响应 `bd__cbs__xxx({...})` → 内部 JSON；直接返回 JSON 的也能解析
fn unwrap_jsonp(text: &str) -> Option<Value> {
    let trimmed = text.trim_start();
    let inner = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        text
    } else {
        let start = text.find('(')?;
        let end = text.rfind(')')?;
        if end <= start {
            return None;
        }
        &text[start + 1..end]
    };
    serde_json::from_str(&normalize_quotes(&collapse_or_chains(inner))).ok()
}

fn passport_error(value: &Value) -> Option<AppError> {
    // 这个协议里 errno 是字符串（"0"/"110000"）；官方 JS 判定 "110000" 是成功码
    let errno = match value.get("errno") {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.parse::<i64>().ok(),
        _ => None,
    }?;
    if errno == 0 || errno == 110000 {
        return None;
    }
    let msg = ["errstr", "errmsg", "err_msg", "show_msg", "msg"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str).filter(|s| !s.is_empty()))
        .unwrap_or("百度安全验证接口返回错误");
    Some(AppError::Api(format!("{msg}（errno {errno}）")))
}

/// 在 JSON 任意一层找字符串键（getapi 的手机号键名各版本不同，宽松匹配）
fn find_string(value: &Value, key: &str) -> Option<String> {
    match value {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| map.values().find_map(|v| find_string(v, key))),
        Value::Array(list) => list.iter().find_map(|v| find_string(v, key)),
        _ => None,
    }
}

/// 调 passport 的 authwidgetverify；沿用挑战里的 Cookie 并把 Set-Cookie 滚进去
async fn passport_get(http: &Client, challenge: &mut Challenge, query: &[(&str, &str)]) -> Result<Value> {
    let cookie = challenge
        .cookies
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    let response = http
        .get(format!("{PASSPORT}/v2/sapi/authwidgetverify"))
        .header(header::COOKIE, cookie)
        .header(header::USER_AGENT, UA)
        .header(header::REFERER, REFERER)
        .header(header::ACCEPT, "*/*")
        .header("accept-language", "zh-CN,zh;q=0.9")
        .query(query)
        .send()
        .await?;
    for raw in response.headers().get_all(header::SET_COOKIE) {
        let Ok(raw) = raw.to_str() else { continue };
        let Some(pair) = raw.split(';').next().and_then(|pair| pair.split_once('=')) else { continue };
        let (name, value) = (pair.0.trim(), pair.1.trim());
        if !name.is_empty() {
            challenge.cookies.insert(name.to_owned(), value.to_owned());
        }
    }
    let status = response.status();
    let text = response.text().await?;
    match unwrap_jsonp(&text) {
        Some(value) => Ok(value),
        None => {
            // 打完整响应体 + serde 的精确报错位置，一次日志就能定位格式差异
            let preview: String = text.chars().take(4000).collect();
            let reason = diagnose_jsonp(&text);
            eprintln!("[allpan] 百度安全验证响应无法解析v2（HTTP {status}，{reason}）：{preview}");
            Err(AppError::Api(format!("百度安全验证返回了无法识别的内容（HTTP {status}）")))
        }
    }
}

/// 解析失败时给出原因（serde 的行列位置），用于日志诊断
fn diagnose_jsonp(text: &str) -> String {
    let trimmed = text.trim_start();
    let inner = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        text
    } else {
        match (text.find('('), text.rfind(')')) {
            (Some(start), Some(end)) if end > start => &text[start + 1..end],
            _ => return "找不到 JSONP 括号边界".into(),
        }
    };
    let normalized = normalize_quotes(inner);
    match serde_json::from_str::<Value>(&normalized) {
        Ok(_) => "归一化后单独解析正常（问题在括号边界）".into(),
        Err(e) => format!("{e}"),
    }
}

/// 待完成挑战的绑定手机号；没拿到就返回空串，由前端展示通用文案
pub async fn sms_info(http: &Client, account_id: &str) -> Result<String> {
    eprintln!("[allpan] 百度安全验证：getapi 请求（解析 v2）");
    let mut challenge = challenge_of(account_id)?;
    let authtoken = challenge.authtoken.clone();
    let cb = callback();
    let query: [(&str, &str); 17] = [
        ("bankcheck", "1"),
        ("authtoken", &authtoken),
        ("type", ""),
        ("jsonp", "1"),
        ("apiver", "v3"),
        ("verifychannel", ""),
        ("action", "getapi"),
        ("vcode", ""),
        ("questionAndAnswer", ""),
        ("needsid", ""),
        ("rsakey", ""),
        ("countrycode", ""),
        ("winsdk", ""),
        ("authAction", ""),
        ("lang", "zh-CN"),
        ("clientfrom", ""),
        ("callback", &cb),
    ];
    let value = passport_get(http, &mut challenge, &query).await?;
    if let Some(e) = passport_error(&value) {
        return Err(e);
    }
    let phone = find_string(&value, "phone").or_else(|| find_string(&value, "mobile")).unwrap_or_default();
    update(account_id, &challenge);
    Ok(phone)
}

/// 向绑定手机发送短信验证码（action=send）
pub async fn sms_send(http: &Client, account_id: &str) -> Result<()> {
    eprintln!("[allpan] 百度安全验证：send 请求（解析 v2）");
    let mut challenge = challenge_of(account_id)?;
    let authtoken = challenge.authtoken.clone();
    let cb = callback();
    let query: [(&str, &str); 16] = [
        ("authtoken", &authtoken),
        ("type", "mobile"),
        ("jsonp", "1"),
        ("apiver", "v3"),
        ("verifychannel", ""),
        ("action", "send"),
        ("vcode", ""),
        ("questionAndAnswer", ""),
        ("needsid", ""),
        ("rsakey", ""),
        ("countrycode", ""),
        ("winsdk", ""),
        ("authAction", ""),
        ("lang", "zh-CN"),
        ("clientfrom", ""),
        ("callback", &cb),
    ];
    let value = passport_get(http, &mut challenge, &query).await?;
    if let Some(e) = passport_error(&value) {
        return Err(e);
    }
    update(account_id, &challenge);
    Ok(())
}

/// 校验短信验证码（action=check）；通过后挑战即完成，重试原操作就能放行
pub async fn sms_check(http: &Client, account_id: &str, code: &str) -> Result<()> {
    eprintln!("[allpan] 百度安全验证：check 请求（解析 v2）");
    let mut challenge = challenge_of(account_id)?;
    let authtoken = challenge.authtoken.clone();
    let cb = callback();
    let query: [(&str, &str); 17] = [
        ("authtoken", &authtoken),
        ("type", "mobile"),
        ("jsonp", "1"),
        ("apiver", "v3"),
        ("verifychannel", ""),
        ("action", "check"),
        ("vcode", code),
        ("questionAndAnswer", ""),
        ("needsid", ""),
        ("rsakey", ""),
        ("countrycode", ""),
        ("secret", ""),
        ("winsdk", ""),
        ("authAction", ""),
        ("lang", "zh-CN"),
        ("clientfrom", ""),
        ("callback", &cb),
    ];
    let value = passport_get(http, &mut challenge, &query).await?;
    if let Some(e) = passport_error(&value) {
        return Err(e);
    }
    // 校验通过：passport 会话 Cookie 是后续敏感操作的放行凭证（官方 JS 通过后
    // 只带原 Cookie 重试业务请求），登记给驱动合并；顺便打出名字便于排查
    save_verified(account_id, challenge.cookies.clone());
    let names: Vec<String> = challenge.cookies.keys().cloned().collect();
    eprintln!("[allpan] 百度安全验证通过，passport 会话 Cookie：{}", names.join(","));
    drop_challenge(account_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 抓包原文形态：单引号 + errno 是字符串
    #[test]
    fn jsonp_single_quotes_parse() {
        let text = r#"bd__cbs__82b17e4c({"errno":'110000',"msg":'',"forgot":'http:\/\/passport.baidu.com\/?getpassappeal',"ppHasCard":'0',"data":{"mobile":'177****1234'}})"#;
        let value = unwrap_jsonp(text).expect("应能解析");
        assert!(passport_error(&value).is_none(), "110000 应视为成功");
        assert_eq!(find_string(&value, "mobile").as_deref(), Some("177****1234"));
    }

    #[test]
    fn jsonp_double_quotes_still_work() {
        let value = unwrap_jsonp(r#"bd__cbs__x({"errno":0,"msg":"ok"})"#).expect("应能解析");
        assert!(passport_error(&value).is_none());
    }

    #[test]
    fn jsonp_error_surfaces() {
        let value = unwrap_jsonp(r#"bd__cbs__x({"errno":'5002',"msg":'验证码错误，请重新输入。'})"#).expect("应能解析");
        let e = passport_error(&value).expect("应报错");
        assert!(e.to_string().contains("5002"));
    }

    #[test]
    fn quotes_inside_single_quoted_values() {
        let text = r#"bd__cbs__x({"errno":'0',"msg":'a"b'})"#;
        let value = unwrap_jsonp(text).expect("应能解析");
        assert!(passport_error(&value).is_none());
    }

    /// 日志实测：字面量里有 JS 的 || 表达式，取第一个非空项
    #[test]
    fn js_or_chain_collapses() {
        let text = concat!(
            r#"bd__cbs__x({"errno":'110000',"data":{"mobile":'177********' || '',"#,
            r#"        "username":'' || 'fallback',"empty":'' || ''}})"#
        );
        let value = unwrap_jsonp(text).expect("应能解析");
        assert_eq!(find_string(&value, "mobile").as_deref(), Some("177********"));
        assert_eq!(find_string(&value, "username").as_deref(), Some("fallback"));
    }

    #[test]
    fn handshake_flag_roundtrip() {
        drop_account("test-handshake-account");
        assert!(!handshake_pending("test-handshake-account"));
        save_challenge("test-handshake-account", "t", BTreeMap::new());
        save_verified("test-handshake-account", BTreeMap::from([("A".into(), "1".into())]));
        assert!(handshake_pending("test-handshake-account"));
        mark_handshake_done("test-handshake-account");
        assert!(!handshake_pending("test-handshake-account"));
        // 新挑战开启新一轮验证，握手标记重置
        save_challenge("test-handshake-account", "t2", BTreeMap::new());
        assert!(handshake_pending("test-handshake-account"));
        drop_account("test-handshake-account");
        assert!(!handshake_pending("test-handshake-account"));
    }

    /// 用户日志里的原样响应体（含缩进、+/=、\/ 转义）
    #[test]
    fn jsonp_exact_recyclebin_body() {
        let text = concat!(
            r#"bd__cbs__e12aede0({"errno":'110000',"msg":'',"forgot":'http:\/\/passport.baidu.com\/?getpassappeal&tpl=&code=98CYeNRkFiCU9UYSPD0h_hbycrhgH4FA77RJGNSdHblMd3tYC3U4H1pweZTAguYO&bdToken=8fbea8228a16f7510370a79da1e20fec',"#,
            r#"    "ppEncryptuid":'+p9+EzKXrYo\/qRJeCgOT8mUGnbEg8nKCUTvLWMX6WgI=',    "ppAuthName":'recyclebin',    "ppNewAuthName":'',    "ppHasCard":'0',    "ppBindAction":'',"data":{"mobile":'177****1234'}})"#
        );
        let value = unwrap_jsonp(text).expect("抓包原文应能解析");
        assert!(passport_error(&value).is_none());
        assert_eq!(find_string(&value, "mobile").as_deref(), Some("177****1234"));
    }
}
