//! 识别粘贴的分享链接（可以是整段分享文案），提取网盘类型、分享 ID 和提取码。

use serde::Serialize;

use crate::drive::DriveKind;

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedShare {
    pub kind: DriveKind,
    /// 百度网盘是 surl（链接 /s/ 后面去掉开头的 "1"），阿里云盘是 share_id
    pub share_id: String,
    pub password: Option<String>,
}

const PASSWORD_KEYS: [&str; 4] = ["提取码", "访问码", "密码", "pwd"];

pub fn parse(text: &str) -> Option<ParsedShare> {
    // 只转换 ASCII 大小写，字节位置和原文一致，提取码可以从原文里按位置取
    let lower = text.to_ascii_lowercase();
    let (kind, share_id, from) = baidu(text, &lower)
        .or_else(|| lanzou(text, &lower))
        .or_else(|| quark(text, &lower))
        .or_else(|| xunlei(text, &lower))
        .or_else(|| alipan(text, &lower))
        .or_else(|| c139(text, &lower))
        .or_else(|| guangya(text, &lower))
        .or_else(|| pan123(text, &lower))
        .or_else(|| ilanzou(text, &lower))
        // 口令最后匹配：文案里同时有正式链接时用链接
        .or_else(|| c139_kouling(text))?;
    Some(ParsedShare { kind, share_id, password: password(text, &lower, from) })
}

/// 蓝奏云：域名族 lanzou* / lan[zs]o[ux] / lanzn，shareId 是路径末段（i… 文件 / b… 文件夹）；
/// 前置边界避免把 www.ilanzou.com（优享版）误判成蓝奏云
fn lanzou(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    // lanzou 后面可以再跟一个字母（lanzoui、lanzoux、lanzouw…），域名族会不断换新
    let prefixes = ["lanzou", "lansou", "lanzox", "lansox", "lanzos", "lanzn"]
        .into_iter()
        .map(str::to_owned)
        .chain(('a'..='z').map(|c| format!("lanzou{c}")));
    for prefix in prefixes {
        let marker = format!("{prefix}.");
        let mut search = 0;
        while let Some(i) = lower[search..].find(&marker) {
            let before = lower[..search + i].chars().next_back();
            // 域名前必须是开头、"/" 或 "."（子域），否则像 "ilanzou.com" 会误判
            if !matches!(before, None | Some('.') | Some('/')) {
                search += i + marker.len();
                continue;
            }
            // 标记之后是 TLD（com/net/org/cn），跳过它和后面的 "/" 才是 shareId
            let tld_start = search + i + marker.len();
            let tld = token(&lower[tld_start..], |c| c.is_ascii_alphabetic());
            if !matches!(tld, "com" | "net" | "org" | "cn") {
                search += i + marker.len();
                continue;
            }
            let slash_start = tld_start + tld.len();
            if !lower[slash_start..].starts_with('/') {
                search += i + marker.len();
                continue;
            }
            let id = token(&text[slash_start + 1..], |c| c.is_ascii_alphanumeric());
            if !id.is_empty() {
                // 带上完整主机名（含子域）：经典蓝奏云的分享页要按原域名打开
                let host_start = lower[..search + i]
                    .char_indices()
                    .rev()
                    .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '.' || *c == '-'))
                    .map_or(0, |(p, c)| p + c.len_utf8());
                let host = &lower[host_start..slash_start];
                return Some((DriveKind::Lanzou, format!("{LANZOU_CLASSIC}{host}/{id}"), slash_start + 1));
            }
            search += i + marker.len();
        }
    }
    None
}

/// 蓝奏云优享版：www.ilanzou.com/s/{shareId}，由蓝奏云账号（优享版接口）打开
fn ilanzou(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    let (start, rest) = after(text, lower, "ilanzou.com/s/")?;
    let id = token(rest, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    (!id.is_empty()).then(|| (DriveKind::Lanzou, id.to_owned(), start))
}

/// 123 云盘：123pan.com / 123865.com / 123684.com 等 /s/ 短码
fn pan123(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    for host in ["www.123pan.com", "www.123865.com", "www.123684.com", "123pan.com"] {
        if let Some((start, rest)) = after(text, lower, &format!("{host}/s/")) {
            let id = token(rest, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !id.is_empty() {
                return Some((DriveKind::Pan123, id.to_owned(), start));
            }
        }
    }
    None
}

/// 夸克的分享码就是链接 /s/ 后面那一段，口令形式 "#/s/xxx#提取码"；UC 网盘同一套后端，链接格式相同
fn quark(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    for (prefix, kind) in [("pan.quark.cn/s/", DriveKind::Quark), ("drive.uc.cn/s/", DriveKind::Uc)] {
        if let Some((start, rest)) = after(text, lower, prefix) {
            let id = token(rest, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            if !id.is_empty() {
                return Some((kind, id.to_owned(), start));
            }
        }
    }
    None
}

/// 迅雷：pan.xunlei.com/s/{share_id}，提取码通常在 ?pwd=
fn xunlei(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    if let Some((start, rest)) = after(text, lower, "pan.xunlei.com/s/") {
        let id = token(rest, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !id.is_empty() {
            return Some((DriveKind::Xunlei, id.to_owned(), start));
        }
    }
    None
}

/// 移动云盘：yun.139.com/shareweb/#/w/i/{linkID}
fn c139(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    let (start, rest) = after(text, lower, "yun.139.com/shareweb/")?;
    let marker = rest.to_ascii_lowercase().find("/w/i/")?;
    let id = token(&rest[marker + "/w/i/".len()..], |c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    (!id.is_empty()).then(|| (DriveKind::C139, id.to_owned(), start))
}

/// 经典蓝奏云的 share_id 是 "classic:{主机}/{短码}"，和优享版的纯短码区分开
pub const LANZOU_CLASSIC: &str = "classic:";

/// 移动云盘口令解析出的 share_id 带这个前缀，由移动云盘驱动先换成正式分享
pub const C139_KOULING: &str = "kouling:";

/// 移动云盘口令：/*{口令}:/，口令是 1～64 个字母、数字、汉字、_ 或 -
fn c139_kouling(text: &str) -> Option<(DriveKind, String, usize)> {
    let mut from = 0;
    while let Some(pos) = text[from..].find("/*") {
        let start = from + pos;
        let body = &text[start + 2..];
        let code: String = body.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-').collect();
        if (1..=64).contains(&code.chars().count()) && body[code.len()..].starts_with(":/") {
            return Some((DriveKind::C139, format!("{C139_KOULING}{code}"), start));
        }
        from = start + 2;
    }
    None
}

/// 光鸭云盘：guangyapan.com/s/{shareId}
fn guangya(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    let (start, rest) = after(text, lower, "guangyapan.com/s/")?;
    let id = token(rest, |c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    (!id.is_empty()).then(|| (DriveKind::Guangya, id.to_owned(), start))
}

fn baidu(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    for host in ["pan.baidu.com", "yun.baidu.com"] {
        if let Some((start, rest)) = after(text, lower, &format!("{host}/s/")) {
            let id = token(rest, id_char);
            if let Some(surl) = id.strip_prefix('1').filter(|s| !s.is_empty()) {
                return Some((DriveKind::Baidu, surl.to_owned(), start));
            }
        }
        // 旧格式：/share/init?surl=xxx，这里的 surl 本来就不带 "1"
        if let Some((start, rest)) = after(text, lower, &format!("{host}/share/init?surl=")) {
            let surl = token(rest, id_char);
            if !surl.is_empty() {
                return Some((DriveKind::Baidu, surl.to_owned(), start));
            }
        }
    }
    None
}

fn alipan(text: &str, lower: &str) -> Option<(DriveKind, String, usize)> {
    for marker in ["alipan.com/s/", "aliyundrive.com/s/"] {
        if let Some((start, rest)) = after(text, lower, marker) {
            let id = token(rest, |c| c.is_ascii_alphanumeric());
            if !id.is_empty() {
                return Some((DriveKind::Alipan, id.to_owned(), start));
            }
        }
    }
    None
}

/// 先找链接里的 pwd= 参数，再找文案里的「提取码：xxxx」
fn password(text: &str, lower: &str, from: usize) -> Option<String> {
    let valid = |p: &str| (4..=8).contains(&p.len());
    if let Some(i) = lower[from..].find("pwd=") {
        let p = token(&text[from + i + 4..], |c| c.is_ascii_alphanumeric());
        if valid(p) {
            return Some(p.to_owned());
        }
    }
    for key in PASSWORD_KEYS {
        let mut search = 0;
        while let Some(i) = lower[search..].find(key) {
            let end = search + i + key.len();
            let rest = text[end..].trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '：' | '='));
            let p = token(rest, |c| c.is_ascii_alphanumeric());
            if valid(p) {
                return Some(p.to_owned());
            }
            search = end;
        }
    }
    None
}

/// marker 之后的原文和它的起始位置
fn after<'a>(text: &'a str, lower: &str, marker: &str) -> Option<(usize, &'a str)> {
    let start = lower.find(marker)? + marker.len();
    Some((start, &text[start..]))
}

fn token(s: &str, valid: impl Fn(char) -> bool) -> &str {
    &s[..s.find(|c: char| !valid(c)).unwrap_or(s.len())]
}

fn id_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(kind: DriveKind, id: &str, password: Option<&str>) -> Option<ParsedShare> {
        Some(ParsedShare { kind, share_id: id.to_owned(), password: password.map(str::to_owned) })
    }

    #[test]
    fn baidu_links() {
        assert_eq!(
            parse("链接: https://pan.baidu.com/s/1AbC-dE_f?pwd=x1Y2 提取码: x1Y2 复制这段内容打开"),
            share(DriveKind::Baidu, "AbC-dE_f", Some("x1Y2"))
        );
        assert_eq!(
            parse("https://pan.baidu.com/share/init?surl=AbCd 密码：ab12"),
            share(DriveKind::Baidu, "AbCd", Some("ab12"))
        );
        assert_eq!(parse("HTTPS://PAN.BAIDU.COM/s/1xyz"), share(DriveKind::Baidu, "xyz", None));
        assert_eq!(parse("https://pan.baidu.com/s/1"), None);
    }

    #[test]
    fn alipan_links() {
        assert_eq!(
            parse("「文件」https://www.alipan.com/s/AbCdEfGh123\n提取码: 9z8y"),
            share(DriveKind::Alipan, "AbCdEfGh123", Some("9z8y"))
        );
        assert_eq!(parse("https://www.aliyundrive.com/s/XyZ/folder/abc"), share(DriveKind::Alipan, "XyZ", None));
    }

    #[test]
    fn quark_links() {
        assert_eq!(
            parse("链接：https://pan.quark.cn/s/abc123_XY 提取码：8fJk"),
            share(DriveKind::Quark, "abc123_XY", Some("8fJk"))
        );
        // 夸克口令里的提取码
        assert_eq!(parse("复制整段内容 https://pan.quark.cn/s/xyz#/#/s/xyz#9abc"), {
            // 口令形式提取码取不到（不以「提取码：」出现），只认链接
            share(DriveKind::Quark, "xyz", None)
        });
        assert_eq!(parse("https://drive.uc.cn/s/a1b2c3d4 提取码：AbCd"), {
            share(DriveKind::Uc, "a1b2c3d4", Some("AbCd"))
        });
    }

    #[test]
    fn pan123_links() {
        assert_eq!(
            parse("链接：https://www.123pan.com/s/AbC123 提取码：xy89"),
            share(DriveKind::Pan123, "AbC123", Some("xy89"))
        );
        assert_eq!(parse("https://www.123865.com/s/xyZ456"), share(DriveKind::Pan123, "xyZ456", None));
    }

    #[test]
    fn lanzou_links() {
        assert_eq!(
            parse("链接：https://www.lanzou.com/iAbC1 提取码：6y5x"),
            share(DriveKind::Lanzou, "classic:www.lanzou.com/iAbC1", Some("6y5x"))
        );
        assert_eq!(parse("https://lanzoui.com/iXyZ456"), share(DriveKind::Lanzou, "classic:lanzoui.com/iXyZ456", None));
        assert_eq!(parse("https://x.lanzn.com/iAbC789"), share(DriveKind::Lanzou, "classic:x.lanzn.com/iAbC789", None));
        assert_eq!(parse("地址:WWA.Lanzoux.com/b0abc 密码:1a2b"), share(DriveKind::Lanzou, "classic:wwa.lanzoux.com/b0abc", Some("1a2b")));
        // 优享版 ilanzou 走 /s/ 短码，不能被经典蓝奏云规则截成 "s"
        assert_eq!(parse("https://www.ilanzou.com/s/abc123"), share(DriveKind::Lanzou, "abc123", None));
    }

    #[test]
    fn xunlei_links() {
        assert_eq!(
            parse("链接：https://pan.xunlei.com/s/AbC123?pwd=9z8y 提取码：9z8y"),
            share(DriveKind::Xunlei, "AbC123", Some("9z8y"))
        );
        assert_eq!(parse("HTTPS://PAN.XUNLEI.COM/s/xyZ456"), share(DriveKind::Xunlei, "xyZ456", None));
        assert_eq!(
            parse("https://yun.139.com/shareweb/#/w/i/2qjR6Tq2Pb9xH 提取码:ab12 复制内容打开中国移动云盘"),
            share(DriveKind::C139, "2qjR6Tq2Pb9xH", Some("ab12"))
        );
        assert_eq!(
            parse("https://www.guangyapan.com/s/Ab_c-12 提取码：x9y8"),
            share(DriveKind::Guangya, "Ab_c-12", Some("x9y8"))
        );
        assert_eq!(
            parse("复制整段口令 /*KdT8vC:/ 打开中国移动云盘 提取码：ab12"),
            share(DriveKind::C139, "kouling:KdT8vC", Some("ab12"))
        );
        assert_eq!(parse("口令/*移动云盘口令:/"), share(DriveKind::C139, "kouling:移动云盘口令", None));
        assert_eq!(parse("注释 /* 不是口令 */"), None);
    }

    #[test]
    fn unrelated_text() {
        assert_eq!(parse("今天天气不错"), None);
        assert_eq!(parse("https://example.com/s/1abc"), None);
        // 提取码长度不对的不算
        assert_eq!(parse("https://pan.baidu.com/s/1abc 提取码：12"), share(DriveKind::Baidu, "abc", None));
    }
}
